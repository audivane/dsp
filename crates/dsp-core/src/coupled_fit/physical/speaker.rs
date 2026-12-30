//! Offline two-way load. Each circuit trial starts at the same accepted
//! endpoint. Only commit advances the driver, crossover and thermal node.

mod tweeter;

use serde::Deserialize;
use std::f64::consts::{PI, TAU};

const PRESSURE: f64 = 1.184 / TAU;
const X_SCALE: f64 = 0.004;
const U_SCALE: f64 = PI * 0.0275 * 0.0275 * 8.0;
const COPPER: f64 = 0.0039;
const COOLING_TIME: f64 = 4.0;
const HEAT_CAPACITY: f64 = 3.0;
const TWEETER_OHM: f64 = 8.0;

#[derive(Deserialize)]
pub(super) struct Config {
    pub(super) driver: Driver,
    pub(super) scales: [f64; 5],
    pub(super) crossover_hz: f64,
    #[serde(default)]
    pub(super) tweeter: Tweeter,
}

#[derive(Default, Deserialize, serde::Serialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
pub(super) enum Tweeter {
    #[default]
    Flat,
    Physical,
}

// SI parameters supplied by physical._parameters.
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(super) struct Driver {
    pub(super) re: f64,
    le: f64,
    bl: f64,
    mass: f64,
    k: f64,
    damping: f64,
    sd: f64,
    cab: f64,
    mp: f64,
    rp: f64,
    pub(super) vented: bool,
}

struct Coefficients {
    bl: f64,
    k: f64,
    l: f64,
    dl_dx: f64,
}

impl Coefficients {
    // With x held fixed, v = v0 + h * inv_mech * (Bl + i L'/2) i.
    // Substitute in the flux equation and take the root continuous at L' = 0.
    fn current_velocity(
        &self,
        h: f64,
        flux: f64,
        r: f64,
        v0: f64,
        inv_mech: f64,
    ) -> Result<(f64, f64), String> {
        let rhs = flux - h * self.bl * v0;
        let a = h * h * self.bl * inv_mech;
        let b = self.l + h * r + a * self.bl;
        let disc = b * b + 2.0 * a * self.dl_dx * rhs;
        if !disc.is_finite() || disc < 0.0 {
            return Err("invalid speaker current discriminant".into());
        }
        let i = 2.0 * rhs / (b + disc.sqrt());
        let v = v0 + h * inv_mech * (self.bl + 0.5 * self.dl_dx * i) * i;
        Ok((i, v))
    }

    fn force(&self, i: f64, x: f64) -> f64 {
        (self.bl + 0.5 * self.dl_dx * i) * i - self.k * x
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Sample {
    pub woofer_pa: f64,
    pub tweeter_pa: f64,
    pub tw_current_a: f64,
    pub tw_excursion_m: f64,
    pub tw_temp_c: f64,
    tw: tweeter::State,
    pub current_a: f64,
    pub excursion_m: f64,
    pub temp_c: f64,
    pub port_m3_s: f64,
    velocity: f64,
    pressure: f64,
    acceleration: f64,
    port_derivative: f64,
    flux: f64,
    volts: f64,
    back_emf: f64,
    tweeter_v: f64,
}

#[derive(Clone)]
pub struct Speaker {
    driver: Driver,
    scales: [f64; 5],
    h: f64,
    lx: f64,
    hf: f64,
    tweeter: Option<tweeter::Physical>,
    cooling: f64,
    last: Sample,
}

impl Speaker {
    #[cfg(test)]
    fn new(config: &serde_json::Value, rate: f64, idle_v: f64) -> Result<Self, String> {
        Self::from_config(
            Config::deserialize(config).map_err(|e| format!("speaker parameters: {e}"))?,
            rate,
            idle_v,
        )
    }

    pub(super) fn from_config(config: Config, rate: f64, idle_v: f64) -> Result<Self, String> {
        let Config {
            driver: d,
            scales,
            crossover_hz,
            tweeter,
        } = config;
        let h = 0.5 / rate;
        let omega = TAU * crossover_hz;
        let (lx, hf) = if crossover_hz == 0.0 {
            (0.0, 0.0)
        } else {
            (d.re / omega, 1.0 / (1.0 + h * omega))
        };
        let positive = [
            rate, h, d.re, d.le, d.bl, d.mass, d.k, d.damping, d.sd, d.cab, d.mp, d.rp,
        ]
        .into_iter()
        .all(|x| x.is_finite() && x > 0.0);
        if !positive
            || !scales.iter().all(|s| (0.0..=2.0).contains(s))
            || !idle_v.is_finite()
            || !(0.0..=6000.).contains(&crossover_hz)
            || !(2.0..=16.0).contains(&d.re)
            || !(0.00005..=0.003).contains(&d.le)
            || !(0.00349..=0.05001).contains(&d.sd)
            || !omega.is_finite()
            || !lx.is_finite()
        {
            return Err("invalid speaker parameters".into());
        }
        let mut speaker = Self {
            driver: d,
            scales,
            h,
            lx,
            hf,
            tweeter: match tweeter {
                Tweeter::Physical if crossover_hz > 0.0 => Some(tweeter::Physical::new(h, omega)),
                _ => None,
            },
            cooling: -(-2.0 * h / COOLING_TIME).exp_m1(),
            last: Sample::default(),
        };
        speaker.last = speaker.idle(idle_v)?;
        if speaker.tweeter.is_some() {
            speaker.last.tw.cap_v = idle_v;
        }
        Ok(speaker)
    }

    fn coefficients(&self, x: f64) -> Coefficients {
        let d = &self.driver;
        let [motor, spring, inductance, _, _] = self.scales;
        let z = x / X_SCALE;
        let g = 1.0 / (1.0 + z * z);
        let a = z * z * g;
        let b = z * g;
        Coefficients {
            bl: d.bl * (1.0 + motor * (-0.36 * a + 0.06 * b)),
            k: d.k * (1.0 + spring * (1.2 * a + 0.18 * b)),
            l: self.lx + d.le * (1.0 - 0.30 * inductance * b),
            dl_dx: -0.30 * inductance * d.le * (1.0 - z * z) * g * g / X_SCALE,
        }
    }

    // Cold DC operating point for the amplifier's resistive Re load. The
    // tweeter capacitor holds the terminal voltage, and the port vents DC.
    fn idle(&self, volts: f64) -> Result<Sample, String> {
        if volts == 0.0 {
            return Ok(Sample::default());
        }
        let d = &self.driver;
        let i = volts / d.re;
        let pressure = |x| if d.vented { 0.0 } else { -d.sd * x / d.cab };
        let force = |x| self.coefficients(x).force(i, x) + d.sd * pressure(x);
        let mut radius = X_SCALE;
        for _ in 0..64 {
            if force(-radius) >= 0.0 && force(radius) <= 0.0 {
                break;
            }
            radius *= 2.0;
        }
        let (mut lo, mut hi) = (-radius, radius);
        for _ in 0..96 {
            let x = 0.5 * (lo + hi);
            let f = force(x);
            if f.abs() <= 1e-14 * (1.0 + (d.bl * i).abs()) {
                return Ok(Sample {
                    current_a: i,
                    excursion_m: x,
                    flux: self.coefficients(x).l * i,
                    pressure: pressure(x),
                    volts,
                    ..Sample::default()
                });
            }
            if f > 0.0 { lo = x } else { hi = x }
        }
        Err("speaker DC equilibrium did not converge".into())
    }

    pub fn trial(&self, volts: f64) -> Result<(f64, Sample), String> {
        if !volts.is_finite() {
            return Err("nonfinite speaker voltage".into());
        }
        let d = &self.driver;
        let s = &self.last;
        let h = self.h;
        // y_new - h*f_new = y_old + h*f_old. Hold the accepted temperature
        // across both electrical endpoints for this step.
        let r = d.re * (1.0 + COPPER * s.temp_c);
        let flux = s.flux + h * (s.volts - s.back_emf - r * s.current_a + volts);
        let x0 = s.excursion_m + h * s.velocity;
        let momentum = d.mass * (s.velocity + h * s.acceleration);
        let volume = if d.vented {
            d.cab * s.pressure - h * (d.sd * s.velocity + s.port_m3_s)
        } else {
            -d.sd * x0
        };
        let port = d.mp * (s.port_m3_s + h * s.port_derivative);

        // For fixed endpoint coefficients eliminate port, box and velocity.
        // The reluctance force leaves a quadratic in woofer current.
        let mut x = x0 + h * (s.velocity + 2.0 * h * s.acceleration);
        let mut u = s.port_m3_s + 2.0 * h * s.port_derivative;
        for _ in 0..24 {
            let c = self.coefficients(x);
            let w = u / U_SCALE;
            let rp = d.rp * (1.0 + self.scales[3] * 2.0 * w * w / (1.0 + w * w));
            let inv_port = if d.vented { 1.0 / (d.mp + h * rp) } else { 0.0 };
            let inv_box = 1.0 / (d.cab + h * h * inv_port);
            let p0 = (volume - h * port * inv_port) * inv_box;
            let inv_mech = 1.0 / (d.mass + h * d.damping + h * h * (c.k + d.sd * d.sd * inv_box));
            let v0 = (momentum + h * (d.sd * p0 - c.k * x0)) * inv_mech;
            let (i, v) = c.current_velocity(h, flux, r, v0, inv_mech)?;
            let p = p0 - h * d.sd * v * inv_box;
            let x1 = x0 + h * v;
            let u1 = (port + h * p) * inv_port;
            if (x1 - x).abs() <= 1e-13 * X_SCALE && (u1 - u).abs() <= 1e-13 * U_SCALE {
                let acceleration = (c.force(i, x1) - d.damping * v + d.sd * p) / d.mass;
                let du = if d.vented { (p - rp * u1) / d.mp } else { 0.0 };
                let woofer_pa = PRESSURE * (d.sd * acceleration + du);
                // Exponential cooling with mean endpoint copper loss held
                // over the interval. The series crossover coil is lossless.
                let power = self.scales[4] * r * 0.5 * (s.current_a * s.current_a + i * i);
                let temp_c =
                    s.temp_c + self.cooling * (power * COOLING_TIME / HEAT_CAPACITY - s.temp_c);
                let flux = c.l * i;
                let back_emf = c.bl * v;
                let mut sample = Sample {
                    woofer_pa,
                    current_a: i,
                    excursion_m: x1,
                    temp_c,
                    port_m3_s: u1,
                    velocity: v,
                    pressure: p,
                    acceleration,
                    port_derivative: du,
                    flux,
                    volts,
                    back_emf,
                    ..Sample::default()
                };
                if let Some(tweeter) = &self.tweeter {
                    tweeter.trial(self, &mut sample)?;
                } else {
                    // Series Cx = 1/(8*omega) into 8 ohms. Store resistor
                    // voltage so the DC charge is implicit in s.volts.
                    let tweeter_v =
                        self.hf * (volts - s.volts) + (2.0 * self.hf - 1.0) * s.tweeter_v;
                    sample.tweeter_v = tweeter_v;
                    sample.tweeter_pa = 0.40 * tweeter_v;
                    sample.tw_current_a = tweeter_v / TWEETER_OHM;
                }
                let total = i + sample.tw_current_a;
                if ![total, woofer_pa, temp_c, flux, back_emf, p, x1, u1]
                    .into_iter()
                    .all(f64::is_finite)
                {
                    return Err("nonfinite speaker endpoint".into());
                }
                return Ok((total, sample));
            }
            x = x1;
            u = u1;
        }
        Err("speaker endpoint did not converge".into())
    }

    pub fn commit(&mut self, sample: Sample) {
        self.last = sample;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    // physical._parameters(None) with selectable enclosure and mechanisms.
    fn config(vented: bool, hz: f64, scales: [f64; 5]) -> Value {
        json!({
            "driver": {
                "re": 6.4, "le": 0.0007, "bl": 6.103406219663595,
                "mass": 0.005895084903270675, "k": 704.004086464,
                "damping": 0.7275696773872706, "sd": 0.0133,
                "cab": 1.4357871203233255e-7, "mp": 135.92558202267585,
                "rp": 4395.492405662592, "vented": vented
            },
            "scales": scales, "crossover_hz": hz
        })
    }

    fn close(a: f64, b: f64, tol: f64) {
        assert!((a - b).abs() <= tol, "{a} vs {b} (tolerance {tol})");
    }

    #[test]
    fn cold_dc_balance_and_capacitor_charge() {
        for vented in [false, true] {
            for idle in [-0.75, 0.0, 0.62] {
                let cfg = config(vented, 2200.0, [1.0, 1.0, 1.0, 1.0, 0.0]);
                let mut sp = Speaker::new(&cfg, 192000.0, idle).unwrap();
                let x = sp.last.excursion_m;
                for _ in 0..256 {
                    let (total, s) = sp.trial(idle).unwrap();
                    close(total, idle / 6.4, 1e-13);
                    close(s.excursion_m, x, 1e-15);
                    close(s.woofer_pa, 0.0, 1e-12);
                    assert_eq!(s.tweeter_pa, 0.0);
                    close(s.port_m3_s, 0.0, 1e-15);
                    sp.commit(s);
                }
            }
        }
    }

    #[test]
    fn only_accepted_trials_advance_heat_and_crossover() {
        let cfg = config(true, 2200.0, [1.0; 5]);
        let mut sp = Speaker::new(&cfg, 384000.0, 0.0).unwrap();
        for volts in [4.0, 17.0, -8.0, 2.0] {
            let before = sp.last;
            let expected = sp.trial(volts).unwrap();
            sp.trial(-3.0).unwrap();
            assert!(sp.trial(f64::NAN).is_err());
            assert!(sp.trial(f64::MAX).is_err());
            assert_eq!(sp.last, before);
            assert_eq!(sp.trial(volts).unwrap(), expected);
            let (_, s) = expected;
            let watts = 6.4
                * (1.0 + 0.0039 * before.temp_c)
                * (before.current_a.powi(2) + s.current_a.powi(2))
                / 2.0;
            let cool = (-1.0_f64 / (384000.0 * 4.0)).exp();
            close(
                s.temp_c,
                before.temp_c * cool + (1.0 - cool) * watts * 4.0 / 3.0,
                1e-17,
            );
            sp.commit(s);
            assert_eq!(sp.last, s);
        }
    }

    #[test]
    fn nonlinear_endpoints_satisfy_flux_force_and_flow_equations() {
        // Reconstruct each side of the trapezoid from the physical laws
        // independently of the elimination and iteration in trial().
        let rate = 48000.0;
        let h = 0.5 / rate;
        for (vented, fc) in [(false, 0.0), (true, 2200.0)] {
            let cfg = config(vented, fc, [1.0, 1.5, 2.0, 0.5, 1.25]);
            let mut sp = Speaker::new(&cfg, rate, 0.0).unwrap();
            let mut peak_x = 0.0_f64;
            let mut peak_u = 0.0_f64;
            for n in 0..6000 {
                let t = n as f64 / rate;
                let volts = 14.0 * (TAU * 41.0 * t).sin() + 3.0 * (TAU * 997.0 * t).cos();
                let (total, b) = sp.trial(volts).unwrap();
                let a = sp.last;
                let d = &sp.driver;
                let r = d.re * (1.0 + 0.0039 * a.temp_c);
                let endpoint = |s: Sample| {
                    let (x, v, i, u) = (s.excursion_m, s.velocity, s.current_a, s.port_m3_s);
                    let z = x / 0.004;
                    let g = 1.0 + z * z;
                    let bl = d.bl * (1.0 + (0.06 * z - 0.36 * z * z) / g);
                    let k = d.k * (1.0 + (0.27 * z + 1.8 * z * z) / g);
                    let lx = if fc > 0.0 { d.re / (TAU * fc) } else { 0.0 };
                    let flux = (lx + d.le * (1.0 - 0.6 * z / g)) * i;
                    let slope = -0.6 * d.le * (1.0 - z * z) / (0.004 * g * g);
                    let force =
                        bl * i + 0.5 * slope * i * i - k * x - d.damping * v + d.sd * s.pressure;
                    let rp = d.rp * (1.0 + u * u / (U_SCALE * U_SCALE + u * u));
                    let du = if vented {
                        (s.pressure - rp * u) / d.mp
                    } else {
                        0.0
                    };
                    close(s.woofer_pa, PRESSURE * (d.sd * force / d.mass + du), 1e-11);
                    (flux, s.volts - r * i - bl * v, force, du)
                };
                let (fa, ea, ma, ua) = endpoint(a);
                let (fb, eb, mb, ub) = endpoint(b);
                close(fb - fa, h * (ea + eb), 1e-15);
                close(d.mass * (b.velocity - a.velocity), h * (ma + mb), 1e-15);
                close(
                    b.excursion_m - a.excursion_m,
                    h * (a.velocity + b.velocity),
                    1e-16,
                );
                close(
                    d.cab * (b.pressure - a.pressure),
                    -h * (d.sd * (a.velocity + b.velocity) + a.port_m3_s + b.port_m3_s),
                    1e-17,
                );
                close(b.port_m3_s - a.port_m3_s, h * (ua + ub), 1e-15);
                if fc == 0.0 {
                    assert_eq!(total, b.current_a);
                    assert_eq!(b.tweeter_pa, 0.0);
                    assert_eq!(b.port_m3_s, 0.0);
                } else {
                    let cap = 1.0 / (8.0 * TAU * fc);
                    let ia = a.tweeter_pa / (8.0 * 0.40);
                    let ib = total - b.current_a;
                    close(b.tweeter_pa, 0.40 * 8.0 * ib, 1e-14);
                    close(
                        cap * (b.volts - a.volts - 8.0 * (ib - ia)),
                        h * (ia + ib),
                        1e-17,
                    );
                }
                peak_x = peak_x.max(b.excursion_m.abs());
                peak_u = peak_u.max(b.port_m3_s.abs());
                sp.commit(b);
            }
            assert!(peak_x > 0.001);
            assert!(!vented || peak_u > 0.01);
            assert!(sp.last.temp_c > 0.01);
        }
    }

    #[test]
    fn physical_tweeter_precharge_and_trial_isolation() {
        let mut cfg = config(false, 2200.0, [1.0; 5]);
        cfg["tweeter"] = json!("physical");
        for idle in [-0.25, 0.625] {
            let rate = 192000.0;
            let mut sp = Speaker::new(&cfg, rate, idle).unwrap();
            let (_, rest) = sp.trial(idle).unwrap();
            assert_eq!(rest.tw.cap_v, idle);
            assert_eq!(rest.tw_current_a, 0.0);
            assert_eq!(rest.tw_excursion_m, 0.0);
            assert_eq!(rest.tw_temp_c, 0.0);
            assert_eq!(rest.tweeter_pa, 0.0);
            for volts in [4.0, 17.0, -8.0, 2.0] {
                let prev = sp.last;
                let expected = sp.trial(volts).unwrap();
                sp.trial(-3.0).unwrap();
                assert!(sp.trial(f64::MAX).is_err());
                assert_eq!(sp.last, prev);
                assert_eq!(sp.trial(volts).unwrap(), expected);
                let (total, next) = expected;
                assert_eq!(total, next.current_a + next.tw_current_a);
                let cap = 1.0 / (TAU * 2200.0 * 8.0);
                close(
                    cap * (next.tw.cap_v - prev.tw.cap_v),
                    0.5 / rate * (prev.tw_current_a + next.tw_current_a),
                    1e-20,
                );
                assert!(next.tw_temp_c > prev.tw_temp_c);
                sp.commit(next);
            }
        }
    }

    #[test]
    fn invalid_parameters_fail_before_render() {
        let cfg = config(false, 0.0, [0.0; 5]);
        assert!(Speaker::new(&cfg, 0.0, 0.0).is_err());
        assert!(Speaker::new(&cfg, 48000.0, f64::INFINITY).is_err());
        let mut unknown = cfg.clone();
        unknown["tweeter"] = json!("invalid");
        let mut massless = cfg;
        massless["driver"]["mass"] = json!(0.0);
        for bad in [
            config(true, -1.0, [1.0; 5]),
            config(true, 0.0, [2.1; 5]),
            massless,
            unknown,
        ] {
            assert!(Speaker::new(&bad, 48000.0, 0.0).is_err());
        }
    }
}

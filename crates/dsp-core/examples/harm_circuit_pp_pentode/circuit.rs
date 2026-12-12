//! Class AB push-pull power pentodes, transformer secondary feedback.
//!
//! The output stage is a DK netlist. The front end is a reduced equivalent:
//! an input coupling network (outside the loop), an RC-compensated voltage
//! amplifier, a rail-limited phase splitter with its source impedance
//! matrix, and Norton companions for the two series coupling capacitors.
//! The feedback divider senses the secondary in the same Newton solve as
//! the power tubes. Optional local plate feedback (anode to driver, the
//! Schade connection) is a variant, off by default.
//!
//! Pentode law: Norman Koren, "Improved vacuum tube models for SPICE",
//! Eq. (5), <https://www.normankoren.com/Audio/Tubemodspice_article.html>.
//! The space current is shared between plate and screen and conserved:
//! below the plate knee the screen takes what the plate does not collect.
//! The plate voltage passes through a softplus of [`PLATE_SOFT_V`] so the
//! law and its slope stay smooth through Vp = 0.
use super::dk::{Dk, Integrator, MAXK, Netlist, Nonlinear, Stats, StepCtx};
use super::supply::{InputFilter, Rectifier, Supply, SupplyKind};
use std::f64::consts::{PI, TAU};

const B_PLUS: f64 = 390.0;
const R_NOM: f64 = 8.0;
const RAA: f64 = 5_000.0;
const N2: f64 = RAA / R_NOM;
const REF_V: f64 = 16.0; // 16 W into 8 ohms (sine peak).
const PRIMARY_REF_V: f64 = REF_V * TURNS;
const TURNS: f64 = 25.0;
const PLATE_DCR: f64 = 55.0;
const R_GRID_LEAK: f64 = 150e3;
const C_COUPLE: f64 = 1e-6;
const C_CATHODE: f64 = 470e-6;
const FRONT_CURRENT: f64 = 5e-3;
const P_CORE: usize = 6;
const P_SENSE: usize = 7;
const U_RAIL: usize = 0;
const U_CATHODE: usize = 1;
const U_BIAS: usize = 3;
/// The sense port reads this fraction of the primary-referred loop error,
/// so a source the loop cannot follow moves it by volts, not kilovolts
/// (the DK step limit scales every port's Newton step together).
const SENSE_RATIO: f64 = 1.0 / 1024.0;
/// The source's own ceiling (+12 dBFS): a preamp output does not swing
/// further.
const MAX_INPUT: f64 = 4.0;
/// Koren pentode constants (plate and screen perveance, knee voltage).
const KG1: f64 = 890.0;
const KG2: f64 = 4800.0;
const KVB: f64 = 24.0;
/// Width of the plate law's smooth turn-off through Vp = 0, volts.
const PLATE_SOFT_V: f64 = 2.0;
/// Stop operators of the core's Rayleigh (minor-loop) part.
const STOPS: usize = 6;
/// Long-tailed pair plate resistors seen by each coupling capacitor.
const LTP_R: f64 = 12_000.0;
/// Cathodyne: equal plate and cathode loads, triode plate resistance and
/// amplification factor (a medium-mu double triode archetype).
const CATHODYNE_R: f64 = 22_000.0;
const CATHODYNE_RP: f64 = 7_700.0;
const CATHODYNE_MU: f64 = 17.0;
/// Rescue: the substeps a failed sample is retried with.
const RESCUE_SUBSTEPS: usize = 4;
/// A streak of failed samples this long (seconds) restarts from the
/// settled state, faded in over [`RESTART_FADE_S`].
const RESTART_STREAK_S: f64 = 0.005;
const RESTART_FADE_S: f64 = 0.002;
/// Smallest fraction of the source step a held sample retries with.
const MIN_REACH: f64 = 1.0 / 256.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Load {
    Resistive,
    Speaker,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Bias {
    Fixed,
    Cathode,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Splitter {
    LongTailedPair,
    Cathodyne,
}

/// How the two half primaries sit in the winding (sets the leakage
/// between them, the centre tap's common-mode inductance).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Halves {
    /// Half primary, secondary, half primary (P/S/P), the common
    /// interleaved build.
    Sandwich,
    /// Both halves wound together (bifilar) in each primary section.
    Bifilar,
}

#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub load: Load,
    pub bias: Bias,
    pub idle_ma: f64,
    pub splitter: Splitter,
    /// Loaded feedback gain reduction at 1 kHz, into 8 ohms.
    pub feedback_db: f64,
    /// Fraction of one half primary, measured from the centre tap (0 is pentode).
    pub ultralinear: f64,
    pub supply: SupplyKind,
    /// The local cathode/space-current mismatch as a fractional difference.
    pub mismatch: f64,
    /// The core's Rayleigh minor loops (off: its anhysteretic mean curve).
    pub hysteresis: bool,
}

impl Options {
    pub fn silicon() -> Self {
        Self {
            load: Load::Speaker,
            bias: Bias::Fixed,
            idle_ma: 35.0,
            splitter: Splitter::LongTailedPair,
            feedback_db: 14.0,
            ultralinear: 0.0,
            supply: SupplyKind::Rectified {
                rectifier: Rectifier::Silicon,
                filter: InputFilter::Capacitor,
                mains_hz: None,
            },
            mismatch: 0.01,
            hysteresis: true,
        }
    }

    pub fn tube_rectifier() -> Self {
        Self {
            supply: SupplyKind::Rectified {
                rectifier: Rectifier::Tube,
                filter: InputFilter::Capacitor,
                mains_hz: None,
            },
            ..Self::silicon()
        }
    }

    pub fn low_feedback() -> Self {
        Self {
            feedback_db: 6.0,
            ..Self::silicon()
        }
    }
}

/// The core's material: a generalised Frohlich-Kennelly reversible curve
/// with a Rayleigh irreversible part, the form of the production flux
/// layer (`harmonics/layer/flux/transformer.rs`, its `material` table).
#[derive(Clone, Copy, Debug)]
pub struct Material {
    /// Knee order `k`: `H(t) = t / (1 - |t|^k)^(1/k)` against flux over
    /// its saturation value.
    pub knee: i32,
    /// Permeability rise of a large loop over the initial one, as
    /// `rho` in `1 / (1 - rho)`, and the flux (of saturation) it takes.
    pub rise: f64,
    pub rayleigh_to: f64,
    /// Relative slope past saturation (`mu_i / mu_0`).
    pub air: f64,
}

/// Stacked grain-oriented steel: the production table's rise (0.5 by
/// 0.04 of saturation) and air slope. Knee order 2, not the table's 1: an
/// interleaved stack keeps most of its permeability to about 1.5 T of
/// about 2 T, while a first-order Frohlich curve halves its incremental
/// permeability by 0.3 of saturation.
pub const GRAIN_ORIENTED: Material = Material {
    knee: 2,
    rise: 0.5,
    rayleigh_to: 0.04,
    air: 1_000.0,
};

#[derive(Clone, Copy, Debug)]
pub struct Elements {
    /// Primary inductance at the lowest flux (initial permeability), henries.
    pub initial_h: f64,
    /// Plate-to-plate volt-seconds at the material's saturation (t = 1).
    pub saturation_vs: f64,
    pub material: Material,
    pub leakage_h: f64,
    pub halves: Halves,
    pub winding_f: f64,
    /// Each half primary's capacitance to ground (to the secondary and
    /// core of an interleaved build, plus the tube's output capacitance
    /// and wiring), lumped at its plate end. It bounds the centre tap's
    /// common-mode flyback when a tube cuts off.
    pub half_to_ground_f: f64,
    /// Plate-to-driver (Schade) feedback fraction; 0 is none.
    pub local_feedback: f64,
    pub compensation_hz: f64,
    /// Shared screen dropping resistor from B+ (pentode connection). The
    /// screens' current rises with drive (class AB), so this sets how far
    /// they sag on loud passages: 2.2 kohm with 33 uF idles them near
    /// 375 V. Stiffer feeds (a choke node, about 1 kohm) and softer ones
    /// (5.6 kohm) are common too, and the 0 dBFS H3 follows them closely.
    pub screen_dropper_ohm: f64,
    /// Input RC lead (zero, pole), outside the loop: it restores the
    /// treble the loop's dominant pole takes, without opening up the loop
    /// at the leakage resonance.
    pub lead_zero_hz: f64,
    pub lead_pole_hz: f64,
    /// Input coupling network corner, outside the loop.
    pub input_corner_hz: f64,
}

impl Default for Elements {
    fn default() -> Self {
        Self {
            // A 40 W ungapped push-pull core, 5 kohm plate to plate, about
            // 2500 turns on 12 cm2 of iron with a 19 cm path: 40 H at the
            // lowest level (initial permeability about 800), about 80 H on
            // working loops.
            initial_h: 40.0,
            // Rated 40 W (632 V peak) at 30 Hz reaches 3.35 V s, 0.56 of
            // saturation (1.1 T of 2 T on that core).
            saturation_vs: 6.0,
            material: GRAIN_ORIENTED,
            leakage_h: 16.5e-3,
            halves: Halves::Sandwich,
            winding_f: 494e-12,
            half_to_ground_f: 500e-12,
            local_feedback: 0.0,
            compensation_hz: 4.0e3,
            lead_zero_hz: 30e3,
            lead_pole_hz: 70e3,
            screen_dropper_ohm: 2_200.0,
            // With the loop's own corner (about 3 Hz) this gives the
            // layer's 6 Hz single pole within 0.03 dB from 10 Hz.
            input_corner_hz: 4.96,
        }
    }
}

impl Elements {
    /// The Schade variant: 0.102 of each plate fed back to its driver
    /// output, a second 6.4 dB loop (with 14 dB global, about 20 dB in
    /// all; 0.85 ohm source impedance).
    pub fn schade() -> Self {
        Self {
            local_feedback: 0.102,
            ..Self::default()
        }
    }

    /// Centre-tap common-mode inductance (henries). Common-mode current
    /// (both plates drawing together) puts opposing ampere-turns on the
    /// two halves, so it sees their mutual leakage: `L_h (1 - k) / 2` for
    /// half windings of self inductance `L_h` and coupling `k`, a quarter
    /// of the half-to-half leakage measured on one half. With the leakage
    /// field's energy `∫ F² dx` across a 1-D build (Whitlock, "Audio
    /// Transformers", the leakage of layered windings), a P/S/P sandwich
    /// with half primaries and secondary each of thickness `a`, and an
    /// interface gap `g = a / 4`, gives against the full primary's leakage
    /// to the secondary `(2a/3 + 2g + a) / (4 (2a/3 + 2g + a/3)) = 0.361`.
    /// Bifilar halves confine the half-to-half field to the insulation
    /// between adjacent turns, about 1/50 of that.
    pub fn common_mode_h(&self) -> f64 {
        let (a, s, g) = (1.0, 1.0, 0.25);
        let sandwich = (2.0 * a / 3.0 + 2.0 * g + s) / (4.0 * (2.0 * a / 3.0 + 2.0 * g + s / 3.0));
        self.leakage_h
            * match self.halves {
                Halves::Sandwich => sandwich,
                Halves::Bifilar => sandwich / 50.0,
            }
    }
}

#[inline]
fn softplus(x: f64) -> (f64, f64) {
    // ln(1 + e^x) and its slope, stable for every x.
    let e = (-x.abs()).exp();
    let sig = 1.0 / (1.0 + e);
    (
        x.max(0.0) + e.ln_1p(),
        if x >= 0.0 { sig } else { 1.0 - sig },
    )
}

// Returns plate and screen rows, each [value, d/dVp, d/dVg, d/dVs].
fn pentode(vp: f64, vg: f64, vs: f64, scale: f64) -> ([f64; 4], [f64; 4]) {
    let s = vs.max(1.0);
    let x = 60.0 * (1.0 / 7.9 + vg / s);
    let (log, sig) = softplus(x);
    let e = s / 60.0 * log;
    let pow = e.powf(0.35) * scale;
    let q = e * pow;
    let dqg = 1.35 * pow * sig;
    let dqs = if vs > 1.0 {
        1.35 * pow * (log / 60.0 - sig * vg / s)
    } else {
        0.0
    };
    let (soft, dsoft) = softplus(vp / PLATE_SOFT_V);
    let t = soft * PLATE_SOFT_V / KVB;
    let a = t.atan();
    let da = dsoft / (KVB * (1.0 + t * t));
    let mut plate = 2.0 / KG1 * a;
    let mut dp = 2.0 / KG1 * da;
    // Conserved space current: the plate's full share plus the screen's
    // own, split by the plate's collection.
    let screen = PI / KG1 + 1.0 / KG2 - plate;
    let ds = -dp;
    // Below 0 V the plate collects nothing. The law continues there with
    // its slope at 0 V as a conductance on the plate alone: without it a
    // Newton iterate that lands below 0 V sees no slope and bounces by the
    // step limit (no converged point in the benches sits below 0 V).
    if vp < 0.0 {
        plate += 2.0 / KG1 * vp / KVB;
        dp += 2.0 / KG1 / KVB;
    }
    (
        [q * plate, q * dp, dqg * plate, dqs * plate],
        [q * screen, q * ds, dqg * screen, dqs * screen],
    )
}

fn grid(v: f64) -> (f64, f64) {
    // A positive grid collects electrons. A grid stopper limits the current.
    let root = v.max(0.0).sqrt() * 0.00085;
    (v.max(0.0) * root, 1.5 * root)
}

#[derive(Clone, Copy, Default)]
struct Coupling {
    voltage: f64,
    current: f64,
}

/// Both coupling currents and their derivatives.
struct Couplings {
    caps: [Coupling; 2],
    /// d i_s / d (drive_t - v_t): the inverse of the source matrix plus
    /// the capacitors' companion resistance.
    g: [[f64; 2]; 2],
    d_pole: [f64; 2],
    d_plate: [[f64; 2]; 2],
}

/// Precomputed core curve.
#[derive(Clone, Copy)]
struct CoreLaw {
    knee: i32,
    air_from: f64,
    air_h: f64,
    air: f64,
    rise: f64,
    thresholds: [f64; STOPS],
    /// Amperes per unit of the curve, and volt-seconds per unit flux.
    amps: f64,
    sat: f64,
}

impl CoreLaw {
    fn new(parts: &Elements) -> Self {
        let m = parts.material;
        let k = f64::from(m.knee);
        let air_from = (1.0 - m.air.powf(-k / (k + 1.0))).powf(1.0 / k);
        let mut law = Self {
            knee: m.knee,
            air_from,
            air_h: 0.0,
            air: m.air,
            rise: m.rise,
            thresholds: std::array::from_fn(|i| m.rayleigh_to * (i as f64 + 0.5) / STOPS as f64),
            amps: parts.saturation_vs / parts.initial_h,
            sat: parts.saturation_vs,
        };
        law.air_h = law.reversible(air_from).0;
        law
    }

    /// `(H(t), H'(t))`, odd in `t`.
    fn reversible(&self, t: f64) -> (f64, f64) {
        let a = t.abs();
        let (h, d) = if a < self.air_from {
            let q = match self.knee {
                1 => 1.0 / (1.0 - a),
                2 => 1.0 / (1.0 - a * a).sqrt(),
                k => (1.0 - a.powi(k)).powf(-1.0 / f64::from(k)),
            };
            (a * q, q.powi(self.knee + 1))
        } else {
            (self.air_h + self.air * (a - self.air_from), self.air)
        };
        (h.copysign(t), d)
    }
}

#[derive(Clone, Copy)]
struct Devices {
    opt: Options,
    parts: Elements,
    law: CoreLaw,
    beta: f64,
    cathode: f64,
    rail: f64,
    pole: f64,
    pole_rate: f64,
    caps: [Coupling; 2],
    flux: f64,
    core_voltage: f64,
    stops: [f64; STOPS],
    observed: Observed,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Observed {
    pub rail: f64,
    pub grid: [f64; 2],
    pub screen: [f64; 2],
    pub plate: [f64; 2],
    pub plate_a: [f64; 2],
    pub screen_a: [f64; 2],
    pub grid_a: [f64; 2],
    pub flux: f64,
    /// Core magnetising current (plate-to-plate referred), amperes.
    pub core_a: f64,
}

impl Devices {
    fn pole(&self, ctx: StepCtx, sense: f64) -> (f64, f64) {
        let dt = if ctx.integ == Integrator::Trapezoidal {
            0.5
        } else {
            1.0
        };
        let g = ctx.h * self.pole_rate * dt;
        let a = g / (1.0 + g);
        (
            self.pole + a * (sense * self.beta - self.pole),
            a * self.beta,
        )
    }

    /// Open-circuit splitter output for one side, d/d pole, d/d plate.
    fn drive(&self, side: usize, pole: f64, plate: f64) -> (f64, f64, f64) {
        let sign = if side == 0 { 1.0 } else { -1.0 };
        let (split, slope) = match self.opt.splitter {
            Splitter::LongTailedPair => {
                // Tail current steering tends to a limit. Plate resistors
                // turn each branch current into an opposing grid drive.
                let t = (pole / 155.0).tanh();
                (155.0 * t, 1.0 - t * t)
            }
            // Near-unity plate and cathode swing until one side runs out
            // of headroom.
            Splitter::Cathodyne => (pole, 1.0),
        };
        // Both splitter outputs have finite voltage headroom.
        let swing = self.rail * 0.30;
        let command = sign * split + self.parts.local_feedback * (plate + self.cathode - self.rail);
        let t = (command / swing.max(1.0)).tanh();
        let slope_limit = 1.0 - t * t;
        (
            swing * t,
            sign * slope * slope_limit,
            self.parts.local_feedback * slope_limit,
        )
    }

    /// Splitter source impedance matrix: `v_s = drive_s - Z[s][t] i_t`
    /// with `i_t` drawn from output `t` (side 0 is the cathodyne's plate).
    fn source_z(&self) -> [[f64; 2]; 2] {
        match self.opt.splitter {
            Splitter::LongTailedPair => [[LTP_R, 0.0], [0.0, LTP_R]],
            Splitter::Cathodyne => {
                // One triode, equal loads R, common plate current. Solving
                // its small-signal nodes gives the matrix below. Balanced
                // (antiphase) loading sees R rp / D on both outputs; one
                // conducting grid loads one side only, and the plate's
                // impedance (about R) far exceeds the cathode's.
                let (r, rp, mu) = (CATHODYNE_R, CATHODYNE_RP, CATHODYNE_MU);
                let d = rp + (mu + 2.0) * r;
                [
                    [r * (rp + (mu + 1.0) * r) / d, r * r * (mu + 1.0) / d],
                    [r * r / d, r * (rp + r) / d],
                ]
            }
        }
    }

    fn couplings(&self, ctx: StepCtx, vg: [f64; 2], vp: [f64; 2], pole: f64) -> Couplings {
        let trap = ctx.integ == Integrator::Trapezoidal;
        let cap_r = ctx.h / (if trap { 2.0 } else { 1.0 } * C_COUPLE);
        let z = self.source_z();
        let m = [[z[0][0] + cap_r, z[0][1]], [z[1][0], z[1][1] + cap_r]];
        let det = m[0][0] * m[1][1] - m[0][1] * m[1][0];
        let g = [
            [m[1][1] / det, -m[0][1] / det],
            [-m[1][0] / det, m[0][0] / det],
        ];
        let mut e = [0.0; 2];
        let mut history = [0.0; 2];
        let mut d_pole = [0.0; 2];
        let mut d_plate = [0.0; 2];
        for s in 0..2 {
            let (drive, dp, dl) = self.drive(s, pole, vp[s]);
            let last = self.caps[s];
            history[s] = last.voltage + if trap { cap_r * last.current } else { 0.0 };
            e[s] = drive - vg[s] - self.cathode - history[s];
            d_pole[s] = dp;
            d_plate[s] = dl;
        }
        let mut out = Couplings {
            caps: [Coupling::default(); 2],
            g,
            d_pole: [0.0; 2],
            d_plate: [[0.0; 2]; 2],
        };
        for s in 0..2 {
            let current = g[s][0] * e[0] + g[s][1] * e[1];
            out.caps[s] = Coupling {
                current,
                voltage: history[s] + cap_r * current,
            };
            out.d_pole[s] = g[s][0] * d_pole[0] + g[s][1] * d_pole[1];
            out.d_plate[s] = [g[s][0] * d_plate[0], g[s][1] * d_plate[1]];
        }
        out
    }

    /// Magnetising current (less what the T arms carry), d/dV, flux, stops.
    fn core(&self, ctx: StepCtx, voltage: f64) -> (f64, f64, f64, [f64; STOPS], f64) {
        let trap = ctx.integ == Integrator::Trapezoidal;
        let half_h = if trap { ctx.h * 0.5 } else { ctx.h };
        let flux = self.flux + half_h * (voltage + if trap { self.core_voltage } else { 0.0 });
        let law = &self.law;
        let t = flux / law.sat;
        let (mut current, mut slope) = law.reversible(t);
        current -= law.rise * t;
        slope -= law.rise;
        // Rayleigh minor loops: stop operators with uniform weight over
        // thresholds up to `rayleigh_to` are the Preisach model with
        // uniform density over loop width (Bertotti, "Hysteresis in
        // Magnetism", ch. 9). Each reversal restarts at the initial
        // permeability, large loops average `1 - rise` of it. Newton
        // trials start from the last accepted state. Off: the mean curve.
        let mut stops = self.stops;
        if self.opt.hysteresis {
            let w = law.rise / STOPS as f64;
            let dt = t - self.flux / law.sat;
            for (state, &r) in stops.iter_mut().zip(&law.thresholds) {
                let trial = *state + dt;
                *state = trial.clamp(-r, r);
                current += w * *state;
                if trial.abs() < r {
                    slope += w;
                }
            }
        }
        let arms = 1.0 / (2.0 * HALF_ARM);
        let total = law.amps * current;
        (
            total - flux * arms,
            (slope * law.amps / law.sat - arms) * half_h,
            flux,
            stops,
            total,
        )
    }
}

impl Nonlinear for Devices {
    fn eval(&self, ctx: StepCtx, v: &[f64], i: &mut [f64], j: &mut [[f64; MAXK]; MAXK]) {
        let (pole, d_pole) = self.pole(ctx, v[P_SENSE]);
        let c = self.couplings(ctx, [v[1], v[4]], [v[0], v[3]], pole);
        for side in 0..2 {
            let p = 3 * side;
            let q = 3 * (1 - side);
            let tap = self.opt.ultralinear;
            let rest = 1.0 - tap;
            let (mut plate, mut screen) =
                pentode(v[p], v[p + 1], self.screen_voltage(v, p), self.scale(side));
            if tap > 0.0 {
                // Ideal tap referred to the plate and centre terminals.
                // Vg2 = t*Vp + (1-t)*Vs, so conserving power reflects
                // t*Ig2 into the plate and (1-t)*Ig2 into the screen feed.
                for row in [&mut plate, &mut screen] {
                    row[1] += tap * row[3];
                    row[3] *= rest;
                }
                for k in 0..plate.len() {
                    plate[k] += tap * screen[k];
                    screen[k] *= rest;
                }
            }
            i[p] = plate[0];
            i[p + 2] = screen[0];
            j[p][p..p + 3].copy_from_slice(&plate[1..]);
            j[p + 2][p..p + 3].copy_from_slice(&screen[1..]);
            let (ig, dig) = grid(v[p + 1]);
            i[p + 1] = ig - c.caps[side].current;
            j[p + 1][p + 1] = dig + c.g[side][side];
            j[p + 1][q + 1] = c.g[side][1 - side];
            j[p + 1][p] = -c.d_plate[side][side];
            j[p + 1][q] = -c.d_plate[side][1 - side];
            j[p + 1][P_SENSE] = -c.d_pole[side] * d_pole;
        }
        (i[P_CORE], j[P_CORE][P_CORE], ..) = self.core(ctx, v[P_CORE]);
        i[P_SENSE] = 0.0;
    }

    fn commit(&mut self, ctx: StepCtx, v: &[f64]) {
        let pole = self.pole(ctx, v[P_SENSE]).0;
        let c = self.couplings(ctx, [v[1], v[4]], [v[0], v[3]], pole);
        self.caps = c.caps;
        self.pole = if ctx.integ == Integrator::Trapezoidal {
            2.0 * pole - self.pole
        } else {
            pole
        };
        let core_a;
        (_, _, self.flux, self.stops, core_a) = self.core(ctx, v[P_CORE]);
        self.core_voltage = v[P_CORE];
        self.observed.rail = self.rail;
        self.observed.flux = self.flux;
        self.observed.core_a = core_a;
        for side in 0..2 {
            let p = 3 * side;
            let vs = self.screen_voltage(v, p);
            let (plate, screen) = pentode(v[p], v[p + 1], vs, self.scale(side));
            self.observed.plate[side] = v[p];
            self.observed.grid[side] = v[p + 1];
            self.observed.screen[side] = vs;
            self.observed.plate_a[side] = plate[0];
            self.observed.screen_a[side] = screen[0];
            self.observed.grid_a[side] = grid(v[p + 1]).0;
        }
    }
}

impl Devices {
    fn screen_voltage(&self, v: &[f64], plate: usize) -> f64 {
        let tap = self.opt.ultralinear;
        v[plate + 2] + tap * (v[plate] - v[plate + 2])
    }

    fn scale(&self, side: usize) -> f64 {
        if side == 0 {
            1.0 + self.opt.mismatch * 0.5
        } else {
            1.0 - self.opt.mismatch * 0.5
        }
    }
}

/// Linear T-arm inductance of each half (the magnetising branch carries
/// the rest; it must exceed half the largest incremental inductance).
const HALF_ARM: f64 = 128.0;

// Half arms of a tightly coupled centre-tapped winding have equal self L
// and negative mutual L when referenced outward from the CT. Its exact T
// equivalent has equal positive series arms and a negative common arm,
// leaving the common-mode inductance of [`Elements::common_mode_h`], so
// B+ drives common mode while almost all differential flux crosses the
// nonlinear core branch.
fn build(opt: Options, parts: Elements, closed: bool) -> Netlist {
    let mut n = Netlist::default();
    let rail = n.node();
    let cathode = n.node();
    let centre = n.node();
    let bias = n.node();
    n.vsrc(rail, 0);
    n.vsrc(cathode, 0);
    n.l(centre, rail, parts.common_mode_h() - HALF_ARM * 0.5);
    let mut ends = [0; 2];
    let mut ports = [(0, 0); 6];
    let screen_bus = if opt.ultralinear > 0.0 {
        rail
    } else {
        let bus = n.node();
        n.r(rail, bus, parts.screen_dropper_ohm);
        n.c(bus, 0, 33e-6);
        bus
    };
    for (side, end) in ends.iter_mut().enumerate() {
        *end = n.node();
        let plate = n.node();
        let grid = n.node();
        let screen = n.node();
        n.l(centre, *end, HALF_ARM);
        n.c(*end, 0, parts.half_to_ground_f);
        n.r(screen_bus, screen, screen_stopper(opt));
        n.r(*end, plate, PLATE_DCR);
        n.r(grid, bias, R_GRID_LEAK);
        let p = 3 * side;
        ports[p..p + 3].copy_from_slice(&[(plate, cathode), (grid, cathode), (screen, cathode)]);
    }
    let after_leakage = n.node();
    let output = n.node();
    n.l(ends[1], after_leakage, parts.leakage_h);
    n.r(after_leakage, output, N2 * 0.15);
    n.c(output, ends[0], parts.winding_f);
    match opt.load {
        Load::Resistive => n.r(output, ends[0], RAA),
        Load::Speaker => speaker(&mut n, output, ends[0]),
    }
    let input = n.node();
    n.vsrc(input, ends[0]);
    n.vsrc(bias, 0);
    for (a, b) in ports {
        n.port(a, b);
    }
    n.port(ends[1], ends[0]);
    let feedback_ref = if closed { output } else { ends[0] };
    let sense = n.node();
    // Primary-referred feedback voltage is scaled back to the front end.
    // Large resistances make the sensing branch load the secondary lightly.
    n.r(input, sense, 1e9 * (1.0 - SENSE_RATIO));
    n.r(sense, feedback_ref, 1e9 * SENSE_RATIO);
    n.port(sense, feedback_ref);
    n.isrc(output, ends[0]); // optional secondary test current, primary referred
    n.output(output, ends[0]);
    n
}

fn screen_stopper(opt: Options) -> f64 {
    if opt.ultralinear > 0.0 {
        // Refer the screen stopper through the ideal tap's voltage and
        // current ratios. The plate is the end of the winding as seen
        // by the tap, including its small winding resistance.
        470.0 / (1.0 - opt.ultralinear).powi(2)
    } else {
        820.0
    }
}

// The default ported two-way network, referred to the full primary.
// Same physical elements as the SE study and the protocol load.
fn speaker(n: &mut Netlist, hot: usize, cold: usize) {
    let r = |n: &mut Netlist, a, b, ohm| n.r(a, b, N2 * ohm);
    let l = |n: &mut Netlist, a, b, h| n.l(a, b, N2 * h);
    let c = |n: &mut Netlist, a, b, f| n.c(a, b, f / N2);
    let w1 = n.node();
    let w2 = n.node();
    let w3 = n.node();
    r(n, hot, w1, 5.8);
    l(n, w1, w2, 0.55e-3);
    l(n, w2, w3, 0.34e-3);
    r(n, w2, w3, 17.0);
    let w0 = TAU * 66.0;
    let lm = 39.0 / (w0 * 4.8);
    r(n, w3, cold, 39.0);
    l(n, w3, cold, lm);
    c(n, w3, cold, 1.0 / (w0 * w0 * lm));
    let w4 = n.node();
    let w5 = n.node();
    let lp = lm / 0.89;
    r(n, w3, w4, 1.3);
    l(n, w4, w5, lp);
    c(n, w5, cold, 1.0 / ((TAU * 47.0).powi(2) * lp));
    let t1 = n.node();
    let t2 = n.node();
    r(n, hot, t1, 7.4);
    c(n, t1, t2, 4.5e-6);
    l(n, t2, cold, 0.033e-3);
}

/// Idle plate and screen voltage and current of one tube at grid `-bias`.
fn idle_point(opt: Options, parts: &Elements, bias: f64) -> (f64, f64, f64, f64) {
    let cathode = if opt.bias == Bias::Cathode { bias } else { 0.0 };
    let iq = opt.idle_ma * 1e-3;
    let vp = B_PLUS - iq * PLATE_DCR - cathode;
    // Screen feed: per tube, its stopper plus twice the shared dropper.
    let r = if opt.ultralinear > 0.0 {
        470.0
    } else {
        2.0 * parts.screen_dropper_ohm + 820.0
    };
    let (mut lo, mut hi) = (1.0, B_PLUS - cathode);
    for _ in 0..48 {
        let vs = (lo + hi) * 0.5;
        let is = pentode(vp, -bias, vs, 1.0).1[0];
        if vs + r * is > B_PLUS - cathode {
            hi = vs;
        } else {
            lo = vs;
        }
    }
    let vs = (lo + hi) * 0.5;
    let (plate, screen) = pentode(vp, -bias, vs, 1.0);
    (vp, vs, plate[0], screen[0])
}

#[derive(Clone)]
pub struct Amp {
    dk: Dk,
    fine: Dk,
    checkpoint: Dk,
    initial_dk: Dk,
    dev: Devices,
    initial_dev: Devices,
    supply: Supply,
    initial_supply: Supply,
    cathode_r: f64,
    grid_bias: f64,
    cathode: f64,
    last: f64,
    last_x: f64,
    input_rc: f64,
    input_hp: (f64, f64),
    input_hp_a: f64,
    fade: f64,
    reach: f64,
    pub rate: f64,
    pub input_scale: f64,
    pub loop_beta: f64,
    /// Samples rescued by substeps, samples held, restarts.
    pub rescued: u64,
    pub held: u64,
    pub resets: u64,
    streak: u32,
}

impl Amp {
    pub fn new(opt: Options, parts: Elements, rate: f64) -> Result<Self, String> {
        // Calibrate the divider on a regulated 8-ohm bench. The same divider
        // and input sensitivity are used for both loads and all supplies.
        let bench = Options {
            load: Load::Resistive,
            supply: SupplyKind::Regulated,
            ..opt
        };
        let open = Self::build(bench, parts, rate, 0.0)?.gain(1000.0);
        if !(open.is_finite() && open > 0.0) {
            return Err(format!("open-loop calibration {open}: {opt:?}"));
        }
        let beta = (10f64.powf(opt.feedback_db / 20.0) - 1.0) / open;
        let closed = if beta > 0.0 {
            Self::build(bench, parts, rate, beta)?.gain(1000.0)
        } else {
            open
        };
        if !(closed.is_finite() && closed > 0.0) {
            return Err(format!("closed-loop calibration {closed}: {opt:?}"));
        }
        let mut amp = Self::build(opt, parts, rate, beta)?;
        amp.input_scale = 1.0 / closed;
        Ok(amp)
    }

    fn build(opt: Options, parts: Elements, rate: f64, beta: f64) -> Result<Self, String> {
        // Solve the nominal bias including the screen dropping network, DCR
        // and (when selected) rise of the shared cathode. Supply settles
        // independently at this load current.
        let iq = opt.idle_ma * 1e-3;
        let (mut lo, mut hi) = (0.0, 90.0);
        for _ in 0..48 {
            let v = (lo + hi) * 0.5;
            if idle_point(opt, &parts, v).2 > iq {
                lo = v;
            } else {
                hi = v;
            }
        }
        let bias = (lo + hi) * 0.5;
        let (_, _, _, is) = idle_point(opt, &parts, bias);
        let vk = if opt.bias == Bias::Cathode { bias } else { 0.0 };
        // Fixed bias uses a grounded grid-leak source shifted by -bias.
        let grid_bias = if opt.bias == Bias::Fixed { -bias } else { 0.0 };
        let net = build(opt, parts, beta > 0.0);
        let cathode_r = vk / (2.0 * (iq + is));
        let supply = Supply::new(opt.supply, B_PLUS, 2.0 * (iq + is) + FRONT_CURRENT);
        let mut dev = Devices {
            opt,
            parts,
            law: CoreLaw::new(&parts),
            beta: (if beta > 0.0 { beta } else { 1.0 }) / SENSE_RATIO,
            cathode: vk,
            rail: B_PLUS,
            pole: 0.0,
            pole_rate: TAU * parts.compensation_hz,
            caps: [Coupling::default(); 2],
            flux: 0.0,
            core_voltage: 0.0,
            stops: [0.0; STOPS],
            observed: Observed::default(),
        };
        let mut dc = Dk::new(&net, 0.0005, Integrator::BackwardEuler);
        dc.max_iter = 32;
        let mut src = [0.0; 5];
        let mut y = [0.0];
        for s in 0..3600 {
            let ramp = (s as f64 / 300.0).min(1.0);
            src[U_RAIL] = (B_PLUS * ramp).max(1.0);
            src[U_CATHODE] = vk * ramp;
            src[U_BIAS] = grid_bias * ramp;
            dev.rail = src[U_RAIL];
            dev.cathode = src[U_CATHODE];
            dc.step(&src, &mut dev, &mut y);
        }
        if !dev
            .observed
            .plate_a
            .iter()
            .all(|i| (i - iq).abs() < 0.05 * iq)
        {
            return Err(format!("DC operating point: {opt:?}: {:?}", dev.observed));
        }
        let mut dk = Dk::new(&net, 1.0 / rate, Integrator::Trapezoidal);
        dk.max_iter = 12;
        dk.max_dv = 220.0;
        dk.extrapolate = 0.0;
        dk.take_state(&dc);
        let mut fine = Dk::new(
            &net,
            1.0 / (rate * RESCUE_SUBSTEPS as f64),
            Integrator::Trapezoidal,
        );
        fine.max_iter = 12;
        fine.max_dv = 220.0;
        fine.extrapolate = 0.0;
        let g = (PI * parts.input_corner_hz / rate).tan();
        Ok(Self {
            checkpoint: dk.clone(),
            initial_dk: dk.clone(),
            fine,
            dk,
            initial_dev: dev,
            dev,
            initial_supply: supply,
            supply,
            cathode_r,
            grid_bias,
            cathode: vk,
            last: 0.0,
            last_x: 0.0,
            input_rc: 0.0,
            input_hp: (0.0, 0.0),
            input_hp_a: (1.0 - g) / (1.0 + g),
            fade: 1.0,
            reach: 1.0,
            rate,
            input_scale: 1.0,
            loop_beta: beta,
            rescued: 0,
            held: 0,
            resets: 0,
            streak: 0,
        })
    }

    fn gain(&self, f: f64) -> f64 {
        // Bypass calibration and measure raw transfer: 1 primary-reference
        // unit into the (open or closed) voltage amplifier.
        let mut amp = self.clone();
        let mut iq = [0.0, 0.0];
        let omega = TAU * f / self.rate;
        let n = (0.03 * self.rate) as usize;
        for i in 0..2 * n {
            let (sin, cos) = (omega * i as f64).sin_cos();
            let y = amp.step(1e-4 * sin);
            if i >= n {
                iq[0] += y * sin;
                iq[1] += y * cos;
            }
        }
        2.0 * iq[0].hypot(iq[1]) / n as f64 / 1e-4
    }

    pub fn reset(&mut self) {
        self.dk.take_state(&self.initial_dk);
        self.dev = self.initial_dev;
        self.supply = self.initial_supply;
        self.cathode = self.initial_dev.cathode;
        self.streak = 0;
        self.last = 0.0;
        self.last_x = 0.0;
        self.input_rc = 0.0;
        self.input_hp = (0.0, 0.0);
        self.fade = 1.0;
        self.reach = 1.0;
    }

    pub fn set_rail_scale(&mut self, scale: f64) {
        self.supply.nominal = B_PLUS * scale;
    }

    pub fn stats(&self) -> Stats {
        self.dk.stats
    }
    pub fn observed(&self) -> Observed {
        self.dev.observed
    }

    #[inline]
    pub fn step(&mut self, x: f64) -> f64 {
        self.step_with_load(x, 0.0)
    }

    pub fn step_with_load(&mut self, x: f64, extra_load_a: f64) -> f64 {
        // The source's own swing limit, then the input coupling network.
        let x = if x.is_finite() {
            x.clamp(-MAX_INPUT, MAX_INPUT)
        } else {
            0.0
        };
        let (x1, y1) = self.input_hp;
        let hp = self.input_hp_a * y1 + 0.5 * (1.0 + self.input_hp_a) * (x - x1);
        self.input_hp = (x, hp);
        let g = PI * self.dev.parts.lead_pole_hz / self.rate;
        let dx = (hp - self.input_rc) * (g / (1.0 + g));
        let low = self.input_rc + dx;
        let lead = self.dev.parts.lead_pole_hz / self.dev.parts.lead_zero_hz;
        let drive = low + lead * (hp - low);
        // After a failed solve the circuit's drive moves only part of the
        // way toward the source (a slew limit, not a level limit), and the
        // reach doubles back on each converged sample.
        let drive = self.last_x + (drive - self.last_x) * self.reach;
        let scale = self.input_scale * PRIMARY_REF_V / (self.dev.beta * SENSE_RATIO);
        let sources = |drive: f64, rail: f64, cathode: f64, bias: f64| {
            [rail, cathode, drive * scale, bias, extra_load_a / TURNS]
        };
        let mut trial = self.dev;
        trial.cathode = self.cathode;
        trial.rail = self.supply.rail;
        self.checkpoint.take_state(&self.dk);
        let failures = self.dk.stats.failures;
        let mut y = [0.0];
        self.dk.step(
            &sources(drive, self.supply.rail, self.cathode, self.grid_bias),
            &mut trial,
            &mut y,
        );
        let mut ok = self.dk.stats.failures == failures && y[0].is_finite();
        if !ok {
            // DK's last-iterate fallback commits inconsistent histories:
            // roll back, then retry the sample in substeps with the drive
            // interpolated (a quarter of the step per Newton solve).
            self.dk.take_state(&self.checkpoint);
            trial = self.dev;
            trial.cathode = self.cathode;
            trial.rail = self.supply.rail;
            self.fine.take_state(&self.checkpoint);
            let before = self.fine.stats.failures;
            let from = self.last_x;
            for k in 1..=RESCUE_SUBSTEPS {
                let d = from + (drive - from) * k as f64 / RESCUE_SUBSTEPS as f64;
                self.fine.step(
                    &sources(d, self.supply.rail, self.cathode, self.grid_bias),
                    &mut trial,
                    &mut y,
                );
                if self.fine.stats.failures != before {
                    break;
                }
            }
            ok = self.fine.stats.failures == before && y[0].is_finite();
            if ok {
                self.dk.take_state(&self.fine);
                self.rescued += 1;
            }
        }
        self.input_rc = low + dx;
        if !ok {
            // Hold the physical state for one sample (time stands still in
            // the circuit), repeat the last output and halve the reach. A
            // long streak restarts from the settled state and fades in.
            self.held += 1;
            self.streak += 1;
            self.reach = (self.reach * 0.5).max(MIN_REACH);
            if f64::from(self.streak) > RESTART_STREAK_S * self.rate {
                let (hp, rc, last) = (self.input_hp, self.input_rc, self.last);
                self.resets += 1;
                self.reset();
                (self.input_hp, self.input_rc, self.last) = (hp, rc, last);
                self.fade = 0.0;
            }
            return self.last;
        }
        self.dev = trial;
        self.last_x = drive;
        self.streak = 0;
        self.reach = (self.reach * 2.0).min(1.0);
        let o = trial.observed;
        let plates = o.plate_a.iter().sum::<f64>();
        let screens = o.screen_a.iter().sum::<f64>();
        let screen_feed = if trial.opt.ultralinear > 0.0 {
            screens
        } else {
            let bus = o.screen[0] + self.cathode + screen_stopper(trial.opt) * o.screen_a[0];
            (o.rail - bus) / trial.parts.screen_dropper_ohm
        };
        let h = self.dk.ctx.h;
        self.supply.step(plates + screen_feed + FRONT_CURRENT, h);
        if self.cathode_r > 0.0 {
            let load = (plates + screens).max(0.0);
            let target = self.cathode_r * (load + o.grid_a.iter().sum::<f64>());
            self.cathode += (target - self.cathode) * h / (self.cathode_r * C_CATHODE + h);
        }
        let out = (y[0] / PRIMARY_REF_V).clamp(-8.0, 8.0);
        self.fade = (self.fade + 1.0 / (RESTART_FADE_S * self.rate)).min(1.0);
        self.last = self.last + (out - self.last) * self.fade;
        if self.fade >= 1.0 {
            self.last = out;
        }
        self.last
    }
}

// Eliminate local nodes first to keep the Schur complement small.
const SPEAKER: usize = 0;
const EN: usize = 1;
const EP: usize = 2;
const BIAS_BASE: usize = 3;
const DRIVER_N_BASE: usize = 4;
const DRIVER_P_BASE: usize = 5;
const DRIVER_N_EMITTER: usize = 6;
const DRIVER_P_EMITTER: usize = 7;
const INPUT: usize = 8;
const FEEDBACK: usize = 9;
const DIFF_E_IN: usize = 10;
const DIFF_E_FB: usize = 11;
const TAIL: usize = 12;
const MILLER_IN: usize = 13;
const BIAS_TOP: usize = 14;
const BIAS_COLLECTOR: usize = 15;
const VAS: usize = 16;
const OUT: usize = 17;
const N: usize = 18;
const BJTS: [Transistor; 8] = [
    Transistor::new(INPUT, MILLER_IN, DIFF_E_IN, -1.0, SMALL_P),
    Transistor::new(FEEDBACK, NEG, DIFF_E_FB, -1.0, SMALL_P),
    Transistor::new(MILLER_IN, VAS, NEG, 1.0, SMALL_N_FAST),
    Transistor::new(BIAS_BASE, BIAS_COLLECTOR, VAS, 1.0, SMALL_N),
    Transistor::new(DRIVER_N_BASE, POS, DRIVER_N_EMITTER, 1.0, DRIVER_N),
    Transistor::new(DRIVER_P_BASE, NEG, DRIVER_P_EMITTER, -1.0, DRIVER_P),
    Transistor::new(DRIVER_N_EMITTER, POS, EN, 1.0, POWER_N),
    Transistor::new(DRIVER_P_EMITTER, NEG, EP, -1.0, POWER_P),
];

const BATCH: [[usize; 4]; 2] = [[0, 1, 2, 3], [4, 5, 6, 7]];

fn seed_input(volts: &mut Voltages, neg: f64) {
    volts[MILLER_IN] = -neg + 0.62;
}

const BUFFERED: bool = false;
const MIRROR_NODES: Option<[usize; 3]> = None;
const BIAS_TOP_RESISTOR: usize = 4;

const FEEDBACK_COLLECTOR: usize = NEG;
const RAIL_NODES: [usize; 1] = [MILLER_IN];
const VAS_BASE: usize = MILLER_IN;
const FIXED: [Connection; 14] = [
    Connection(INPUT, GROUND),
    Connection(TAIL, DIFF_E_IN),
    Connection(TAIL, DIFF_E_FB),
    Connection(MILLER_IN, NEG),
    Connection(BIAS_TOP, BIAS_BASE),
    Connection(BIAS_BASE, VAS),
    Connection(BIAS_TOP, BIAS_COLLECTOR),
    Connection(BIAS_COLLECTOR, DRIVER_N_BASE),
    Connection(VAS, DRIVER_P_BASE),
    Connection(DRIVER_N_EMITTER, DRIVER_P_EMITTER),
    Connection(EN, OUT),
    Connection(EP, OUT),
    Connection(OUT, SPEAKER),
    Connection(OUT, FEEDBACK),
];
fn resistances(p: Parts) -> [f64; FIXED.len()] {
    [
        p.input_bias_ohm,
        p.input_emitter_ohm,
        p.input_emitter_ohm,
        // Scale the passive collector load with half the tail current so
        // MILLER_IN balances near NEG + 0.62 V across 1..10 mA (310 ohm at 4 mA).
        1240.0 / p.tail_ma,
        p.bias_top_ohm,
        p.bias_bottom_ohm + p.bias_trim_ohm,
        p.bias_compensation_ohm,
        p.driver_base_ohm,
        p.driver_base_ohm,
        p.driver_bridge_ohm,
        p.emitter_ohm,
        p.emitter_ohm,
        p.coil_damping_ohm,
        p.feedback_ohm,
    ]
}

#[cfg(test)]
impl FeedbackAmp {
    pub(super) fn dc_bias(&self) -> (f64, f64) {
        let v = self.idle.volts;
        (
            (v[EN] - v[OUT]) / self.steps[0].parts.emitter_ohm,
            v[SPEAKER],
        )
    }

    pub(super) fn recovering(&self) -> bool {
        self.recovery.is_some() || self.overload_rendering()
    }
}

macro_rules! all_pivots {
    ($($args:tt)*) => { pivots!($($args)*; 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17,) };
}
macro_rules! fixed_indices {
    ($apply:ident, $($args:tt)*) => { $apply!($($args)*; 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13) };
}
macro_rules! device_indices {
    ($apply:ident, $($args:tt)*) => { $apply!($($args)*; 0, 1, 2, 3, 4, 5, 6, 7) };
}
#[cfg(target_arch = "x86_64")]
macro_rules! batch_indices {
    ($apply:ident, $($args:tt)*) => { $apply!($($args)*; 0,1) };
}
#[path = "matrix.rs"]
mod matrix;
#[path = "overload.rs"]
mod overload;
#[path = "vintage_release.rs"]
mod release;
#[cfg(feature = "classab-research-solver")]
#[path = "research.rs"]
mod research;
#[path = "solver.rs"]
mod solver;
#[path = "step.rs"]
mod step;
include!("engine.rs");

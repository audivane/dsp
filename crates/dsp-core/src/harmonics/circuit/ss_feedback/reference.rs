// Eliminate local nodes first to keep the Schur complement small.
const SPEAKER: usize = 0;
const EN: usize = 1;
const EP: usize = 2;
const MIRROR_EN: usize = 3;
const MIRROR_EP: usize = 4;
const VAS_BUFFER: usize = 5;
const BIAS_BASE: usize = 6;
const DRIVER_N_BASE: usize = 7;
const DRIVER_P_BASE: usize = 8;
const DRIVER_N_EMITTER: usize = 9;
const DRIVER_P_EMITTER: usize = 10;
const INPUT: usize = 11;
const FEEDBACK: usize = 12;
const DIFF_E_IN: usize = 13;
const DIFF_E_FB: usize = 14;
const TAIL: usize = 15;
const MIRROR: usize = 16;
const MILLER_IN: usize = 17;
const BIAS_TOP: usize = 18;
const BIAS_COLLECTOR: usize = 19;
const VAS: usize = 20;
const OUT: usize = 21;
const N: usize = 22;
const BJTS: [Transistor; 11] = [
    Transistor::new(INPUT, MILLER_IN, DIFF_E_IN, -1.0, SMALL_P),
    Transistor::new(FEEDBACK, MIRROR, DIFF_E_FB, -1.0, SMALL_P),
    Transistor::new(MIRROR, MILLER_IN, MIRROR_EN, 1.0, SMALL_N),
    Transistor::new(MIRROR, MIRROR, MIRROR_EP, 1.0, SMALL_N),
    Transistor::new(MILLER_IN, GROUND, VAS_BUFFER, 1.0, SMALL_N),
    Transistor::new(VAS_BUFFER, VAS, NEG, 1.0, SMALL_N),
    Transistor::new(BIAS_BASE, BIAS_COLLECTOR, VAS, 1.0, SMALL_N),
    Transistor::new(DRIVER_N_BASE, POS, DRIVER_N_EMITTER, 1.0, DRIVER_N),
    Transistor::new(DRIVER_P_BASE, NEG, DRIVER_P_EMITTER, -1.0, DRIVER_P),
    Transistor::new(DRIVER_N_EMITTER, POS, EN, 1.0, POWER_N),
    Transistor::new(DRIVER_P_EMITTER, NEG, EP, -1.0, POWER_P),
];

/// The transistors evaluated four at a time, grouped by model. The last
/// lane repeats its neighbour so all-lane shortcuts still apply. Both
/// paths keep their results in this layout.
const BATCH: [[usize; 4]; 3] = [[2, 3, 4, 5], [0, 1, 6, 7], [8, 9, 10, 10]];

fn seed_input(volts: &mut Voltages, neg: f64) {
    volts[MIRROR_EN] = -neg + 0.135;
    volts[MIRROR_EP] = -neg + 0.135;
    volts[MIRROR] = -neg + 0.75;
    volts[MILLER_IN] = -neg + 1.23;
    volts[VAS_BUFFER] = -neg + 0.62;
}

const BUFFERED: bool = true;
const MIRROR_NODES: Option<[usize; 3]> = Some([MIRROR, MIRROR_EN, MIRROR_EP]);
const BIAS_TOP_RESISTOR: usize = 6;

const FEEDBACK_COLLECTOR: usize = MIRROR;
const RAIL_NODES: [usize; 5] = [MIRROR_EN, MIRROR_EP, MIRROR, MILLER_IN, VAS_BUFFER];
const VAS_BASE: usize = VAS_BUFFER;
const FIXED: [Connection; 16] = [
    Connection(INPUT, GROUND),
    Connection(TAIL, DIFF_E_IN),
    Connection(TAIL, DIFF_E_FB),
    Connection(MIRROR_EN, NEG),
    Connection(MIRROR_EP, NEG),
    Connection(VAS_BUFFER, NEG),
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
        68.0,
        68.0,
        1000.0,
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

macro_rules! all_pivots {
    ($($args:tt)*) => { pivots!($($args)*; 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21,) };
}
macro_rules! fixed_indices {
    ($apply:ident, $($args:tt)*) => { $apply!($($args)*; 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15) };
}
macro_rules! device_indices {
    ($apply:ident, $($args:tt)*) => { $apply!($($args)*; 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10) };
}
#[cfg(target_arch = "x86_64")]
macro_rules! batch_indices {
    ($apply:ident, $($args:tt)*) => { $apply!($($args)*; 0,1,2) };
}
#[path = "matrix.rs"]
mod matrix;
#[path = "overload.rs"]
mod overload;
#[path = "release.rs"]
mod release;
#[cfg(feature = "classab-research-solver")]
#[path = "research.rs"]
mod research;
#[path = "solver.rs"]
mod solver;
#[path = "step.rs"]
mod step;
#[cfg(test)]
#[path = "tests.rs"]
mod tests;
include!("engine.rs");

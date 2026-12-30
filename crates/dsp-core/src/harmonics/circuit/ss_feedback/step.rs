use super::{
    BATCH, BIAS_TOP, BJTS, Connection, DEVICES, DRIVER_N_EMITTER, DRIVER_P_EMITTER, FEEDBACK,
    GROUND, INPUT, LANE, M, MILLER_IN, NEG, OUT, POS, Parts, SOURCE, SPEAKER, TAIL, VAS, Vector,
    Voltages, components::*, matrix::Matrix,
};
#[cfg(target_arch = "x86_64")]
use super::{BATCHES, Simd4};
use crate::harmonics::circuit::solver::fast_math::Number;

// Expand each stamp in circuit order, with constant device indices.
macro_rules! each_bjt {
    ($index:ident => $body:expr) => {{
        device_indices!(each_bjt, @ $index => $body)
    }};
    (@ $index:ident => $body:expr; $($i:literal),*) => {{
        $({
            const $index: usize = $i;
            $body;
        })*
    }};
}
macro_rules! indexed_array {
    ($index:ident => $body:expr; $($i:literal),*) => {
        [$({const $index: usize = $i; $body}),*]
    };
}
#[derive(Clone, Copy, Debug)]
pub(super) struct Linear {
    pub(super) branch: Connection,
    pub(super) g: f64,
    /// Companion current is `g*v + j`. These coefficients advance the
    /// history from the present terminal voltage and current.
    next_v: f64,
    pub(super) next_i: f64,
}

impl Linear {
    fn resistor(branch: Connection, r: f64) -> Self {
        Self {
            branch,
            g: r.recip(),
            next_v: 0.0,
            next_i: 0.0,
        }
    }

    // Exact series RC / RL companion in terminal coordinates, eliminating
    // the internal node or branch current from the Newton matrix.
    fn rc(branch: Connection, r: f64, c: f64, dt: f64) -> Self {
        if dt.is_infinite() {
            return Self {
                branch,
                g: 0.0,
                next_v: 0.0,
                next_i: 0.0,
            };
        }
        let z = dt / c;
        let g = (r + z).recip();
        Self {
            branch,
            g,
            next_v: -g,
            next_i: g * (r - z),
        }
    }

    fn damped_cap(branch: Connection, c: f64, dt: f64) -> Self {
        let g = 0.5 * c / dt;
        Self {
            branch,
            g,
            next_v: -g,
            next_i: 0.0,
        }
    }

    fn rl(branch: Connection, r: f64, l: f64, dt: f64) -> Self {
        let z = l / dt;
        let g = (r + z).recip();
        Self {
            branch,
            g,
            next_v: g,
            next_i: g * (z - r),
        }
    }

    pub(super) fn history(self, v: f64, i: f64) -> f64 {
        self.next_v * v + self.next_i * i
    }
}

use super::FIXED;
pub(super) const REACTIVE_BRANCHES: [Connection; 8] = [
    Connection(INPUT, SOURCE),
    Connection(FEEDBACK, GROUND),
    Connection(MILLER_IN, VAS),
    Connection(BIAS_TOP, VAS),
    Connection(DRIVER_N_EMITTER, DRIVER_P_EMITTER),
    Connection(OUT, GROUND),
    Connection(OUT, SPEAKER),
    Connection(OUT, FEEDBACK),
];

#[derive(Clone, Debug)]
pub(super) struct Step {
    pub(super) fixed: [Linear; FIXED.len()],
    pub(super) reactive: [Linear; REACTIVE_BRANCHES.len()],
    pub(super) charge_g: f64,
    linear_matrix: Matrix,
    pub(super) bias_headroom: f64,
    pub(super) damp_miller: bool,
    pub(super) load_g: f64,
    pub(super) parts: Parts,
    /// Evaluate the transistors four wide (AVX2 and FMA).
    pub(super) simd: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Point {
    pub(super) volts: Voltages,
    pub(super) current: [f64; REACTIVE_BRANCHES.len()],
    pub(super) charge: [[f64; 2]; BJTS.len()],
    pub(super) draw: [f64; 2],
}

pub(super) struct History<T = f64> {
    pub(super) current: [T; REACTIVE_BRANCHES.len()],
    transistor: [[T; 2]; BJTS.len()],
}

#[derive(Clone, Copy)]
pub(super) struct Frame<T = f64> {
    pub(super) load_current: T,
    pub(super) injection: T,
}

pub(super) trait LimitVoltages<T: Number> {
    fn bjt(&mut self, index: usize, model: Bjt, raw: [T; 2]) -> [T; 2];
    fn source(&mut self, node: usize, raw: T, emitter_drop: f64) -> T;
}

impl Step {
    pub(super) fn new(p: Parts, h: f64, load_g: f64, dc: bool, damp_miller: bool) -> Self {
        let dt = if dc { f64::INFINITY } else { 0.5 * h };
        let resistance = super::resistances(p);
        let fixed = std::array::from_fn(|i| Linear::resistor(FIXED[i], resistance[i]));
        // The bias and driver bypasses and junction charge use backward
        // Euler to damp the fast modes. A failed trapezoidal Miller step
        // can restart from the same physical state with shorter BE steps.
        let reactive = [
            Linear::rc(REACTIVE_BRANCHES[0], 0.0, p.input_cap_uf * 1e-06, dt),
            Linear::rc(
                REACTIVE_BRANCHES[1],
                p.feedback_ground_ohm,
                p.feedback_cap_uf * 1e-6,
                dt,
            ),
            if damp_miller {
                #[cfg(feature = "classab-research-solver")]
                let p_miller =
                    p.miller_pf * crate::harmonics::circuit::research::build().miller_scale;
                #[cfg(not(feature = "classab-research-solver"))]
                let p_miller = p.miller_pf;
                Linear::damped_cap(REACTIVE_BRANCHES[2], p_miller * 1e-12, dt)
            } else {
                Linear::rc(REACTIVE_BRANCHES[2], 0.0, p.miller_pf * 1e-12, dt)
            },
            Linear::damped_cap(REACTIVE_BRANCHES[3], p.bias_bypass_uf * 1e-06, dt),
            Linear::damped_cap(REACTIVE_BRANCHES[4], p.driver_speedup_uf * 1e-06, dt),
            Linear::rc(REACTIVE_BRANCHES[5], p.zobel_ohm, p.zobel_nf * 1e-09, dt),
            Linear::rl(REACTIVE_BRANCHES[6], 0.008, p.output_coil_uh * 1e-06, dt),
            Linear::rc(REACTIVE_BRANCHES[7], 330.0, 15e-12, dt),
        ];
        let mut linear_matrix = Matrix::zero();
        for item in fixed.iter().chain(&reactive) {
            item.branch.slope(item.branch, &mut linear_matrix, item.g);
        }
        *linear_matrix.at_mut(SPEAKER, SPEAKER) += load_g;
        Self {
            fixed,
            reactive,
            charge_g: 0.5 * dt.recip(),
            linear_matrix,
            bias_headroom: 0.12 + p.vas_ma * 0.001 * 100.0,
            damp_miller,
            load_g,
            parts: p,
            simd: crate::math::simd::available(),
        }
    }

    // Keep the node indices constant and the additions in circuit order.
    // Only the conductances and history vary with the build and frame.
    #[inline(always)]
    fn stamp_linear(&self, kcl: &mut Voltages, volts: &Voltages, history: &History) {
        let _: [(); FIXED.len()] = fixed_indices!(indexed_array, I => {
            let branch = FIXED[I];
            branch.current(kcl, self.fixed[I].g * branch.voltage(volts))
        });
        let _: [(); REACTIVE_BRANCHES.len()] = indexed_array!(I => {
            let branch = REACTIVE_BRANCHES[I];
            branch.current(kcl, self.reactive[I].g * branch.voltage(volts) + history.current[I])
        }; 0, 1, 2, 3, 4, 5, 6, 7);
    }

    #[inline]
    pub(super) fn evaluate(
        &self,
        volts: &Voltages,
        history: &History,
        frame: Frame,
        limits: &mut impl LimitVoltages<f64>,
    ) -> Evaluation {
        let mut result = Evaluation {
            kcl: [0.0; M],
            devices: [Junctions::ZERO; BATCH.len()],
            compliance: [0.0; 2],
        };
        result.kcl[SPEAKER] = self.load_g * volts[SPEAKER] + frame.load_current - frame.injection;
        self.stamp_linear(&mut result.kcl, volts, history);
        for (j, (node, current, resistor)) in [
            (TAIL, self.parts.tail_ma * 0.001, 150.0),
            (BIAS_TOP, self.parts.vas_ma * 0.001, 100.0),
        ]
        .into_iter()
        .enumerate()
        {
            let branch = Connection(POS, node);
            let raw = -branch.voltage(volts);
            let limited = limits.source(node, raw, current * resistor);
            let (i, g) = current_source(-limited, current, resistor);
            branch.current(&mut result.kcl, i + g * (limited - raw));
            result.compliance[j] = g;
        }
        #[cfg(feature = "classab-research-solver")]
        let batched = self.simd && super::research::full_charge();
        #[cfg(not(feature = "classab-research-solver"))]
        let batched = self.simd;
        if batched {
            #[cfg(target_arch = "x86_64")]
            // SAFETY: `simd` is set only when the CPU has AVX2 and FMA.
            unsafe {
                result.batched(volts, history, self.charge_g, limits);
            }
        } else {
            each_bjt!(INDEX => result.bjt::<INDEX>(volts, history, self.charge_g, limits));
        }
        result
    }

    pub(super) fn jacobian(&self, ev: &Evaluation) -> Matrix {
        let mut a = self.linear_matrix;
        *a.at_mut(TAIL, TAIL) += ev.compliance[0];
        *a.at_mut(BIAS_TOP, BIAS_TOP) += ev.compliance[1];
        each_bjt!(INDEX => ev.stamp_bjt::<INDEX>(&mut a));
        a
    }

    #[inline]
    pub(super) fn history(&self, state: &Point) -> History {
        History {
            current: std::array::from_fn(|i| {
                let item = self.reactive[i];
                item.history(REACTIVE_BRANCHES[i].voltage(&state.volts), state.current[i])
            }),
            transistor: state.charge.map(|q| q.map(|q| -self.charge_g * q)),
        }
    }

    #[inline]
    pub(super) fn point_from_evaluation(
        &self,
        volts: Voltages,
        history: &History,
        ev: &Evaluation,
    ) -> Point {
        let current = std::array::from_fn(|i| {
            let item = self.reactive[i];
            item.g * REACTIVE_BRANCHES[i].voltage(&volts) + history.current[i]
        });
        Point {
            volts,
            current,
            charge: ev.charges(),
            draw: [ev.kcl[POS], -ev.kcl[NEG]],
        }
    }
}

pub(super) struct Evaluation {
    pub(super) kcl: Voltages,
    /// The transistors' junction values by batch and lane ([`LANE`]).
    devices: [Junctions<[f64; 4]>; BATCH.len()],
    pub(super) compliance: [f64; 2],
}

/// Each transistor's two junction voltages (base-emitter, base-collector).
/// Only the x86_64 AVX2 batched curvature path uses it.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn junction_pairs(volts: &Voltages) -> [[f64; 2]; BJTS.len()] {
    let mut pairs = [[0.0; 2]; BJTS.len()];
    each_bjt!(INDEX => {
        let q = &BJTS[INDEX];
        pairs[INDEX] = [q.sign * q.be.voltage(volts), q.sign * q.bc.voltage(volts)];
    });
    pairs
}

impl Evaluation {
    pub(super) fn charges(&self) -> [[f64; 2]; BJTS.len()] {
        std::array::from_fn(|index| {
            let (b, l) = LANE[index];
            self.devices[b].charge.map(|q| q[l])
        })
    }

    #[inline(always)]
    fn device<const INDEX: usize>(&self) -> Junctions<f64> {
        let (b, l) = LANE[INDEX];
        self.devices[b].map(|x| x[l])
    }

    /// The raw and limited junction voltages of one transistor.
    #[inline(always)]
    fn junction_voltages<const INDEX: usize>(
        volts: &Voltages,
        limits: &mut impl LimitVoltages<f64>,
    ) -> [[f64; 2]; 2] {
        let q = BJTS[INDEX];
        let raw = [q.sign * q.be.voltage(volts), q.sign * q.bc.voltage(volts)];
        [raw, limits.bjt(INDEX, q.model, raw)]
    }

    #[inline(always)]
    fn bjt<const INDEX: usize>(
        &mut self,
        volts: &Voltages,
        history: &History,
        charge_g: f64,
        limits: &mut impl LimitVoltages<f64>,
    ) {
        let [raw, [be, bc]] = Self::junction_voltages::<INDEX>(volts, limits);
        // Production keeps the device constants folded inline.
        #[cfg(feature = "classab-research-solver")]
        let t = if super::research::full_charge() {
            DEVICES[INDEX].eval(be, bc, charge_g)
        } else {
            super::research::eval_without_charge(BJTS[INDEX].model, be, bc, charge_g)
        };
        #[cfg(not(feature = "classab-research-solver"))]
        let t = DEVICES[INDEX].eval(be, bc, charge_g);
        let (b, l) = LANE[INDEX];
        self.devices[b].set_lane(l, &t);
        self.stamp_currents::<INDEX>(history, raw, [be, bc], &t);
    }

    #[cfg(target_arch = "x86_64")]
    #[inline(always)]
    fn eval_batch<const B: usize>(
        &mut self,
        voltages: &[[[f64; 2]; 2]; BJTS.len()],
        charge_g: f64,
    ) {
        let pair = |batch: [usize; 4]| {
            [0, 1].map(|j| Simd4::from_array(batch.map(|index| voltages[index][1][j])))
        };
        const LAST: usize = BATCH.len() - 1;
        const MIRROR: bool = BJTS[BATCH[0][1]].diode() && BATCH[LAST][2] == BATCH[LAST][3];
        if MIRROR && B == 0 {
            let [mirror, output] = BATCHES[0].eval_mirror_pair(
                &BATCHES[LAST],
                pair(BATCH[0]),
                pair(BATCH[LAST]),
                charge_g,
            );
            self.devices[0] = mirror.map(Simd4::to_array);
            self.devices[LAST] = output.map(Simd4::to_array);
        } else if !MIRROR || B != LAST {
            let [be, bc] = pair(BATCH[B]);
            self.devices[B] = BATCHES[B].eval(be, bc, charge_g).map(Simd4::to_array);
        }
    }

    /// Evaluate all transistors four wide.
    ///
    /// # Safety
    ///
    /// The CPU must support AVX2 and FMA.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,fma")]
    unsafe fn batched(
        &mut self,
        volts: &Voltages,
        history: &History,
        charge_g: f64,
        limits: &mut impl LimitVoltages<f64>,
    ) {
        let voltages = device_indices!(indexed_array, INDEX => Self::junction_voltages::<INDEX>(volts, limits));
        batch_indices!(indexed_array, B => self.eval_batch::<B>(&voltages, charge_g));
        each_bjt!(INDEX => {
            let [raw, limited] = voltages[INDEX];
            let t = self.device::<INDEX>();
            self.stamp_currents::<INDEX>(history, raw, limited, &t);
        });
    }

    /// Add one transistor's linearized currents to the nodal residual.
    #[inline(always)]
    fn stamp_currents<const INDEX: usize>(
        &mut self,
        history: &History,
        raw: [f64; 2],
        [be, bc]: [f64; 2],
        t: &Junctions<f64>,
    ) {
        let q = BJTS[INDEX];
        let sign = q.sign;
        let [de, dc] = [raw[0] - be, raw[1] - bc];
        q.ce.current(
            &mut self.kcl,
            sign * (t.transport + t.d_transport[0] * de + t.d_transport[1] * dc),
        );
        for (j, branch) in [q.be, q.bc].into_iter().enumerate() {
            if j == 1 && q.diode() {
                break;
            }
            let history = history.transistor[INDEX][j];
            branch.current(
                &mut self.kcl,
                sign * (t.base[j] + history + t.d_base[j] * [de, dc][j]),
            );
        }
    }
    /// The second-order junction currents for a nodal displacement, four
    /// wide when `simd` is set (the same values as the scalar path).
    pub(super) fn curvature(
        &self,
        volts: &Voltages,
        displacement: &Voltages,
        charge_g: f64,
        simd: bool,
    ) -> Vector {
        let mut kcl = [0.0; M];
        if simd {
            #[cfg(target_arch = "x86_64")]
            // SAFETY: `simd` is set only when the CPU has AVX2 and FMA.
            unsafe {
                self.curvature_batched(volts, displacement, charge_g, &mut kcl);
            }
        } else {
            each_bjt!(INDEX => self.stamp_curvature::<INDEX>(volts, displacement, charge_g, &mut kcl));
        }
        std::array::from_fn(|i| kcl[i])
    }

    /// # Safety
    ///
    /// The CPU must support AVX2 and FMA.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,fma")]
    unsafe fn curvature_batched(
        &self,
        volts: &Voltages,
        delta: &Voltages,
        charge_g: f64,
        kcl: &mut Voltages,
    ) {
        let (at, step) = (junction_pairs(volts), junction_pairs(delta));
        let currents =
            batch_indices!(indexed_array, B => self.curvature_batch::<B>(&at, &step, charge_g));
        each_bjt!(INDEX => {
            let q = &BJTS[INDEX];
            let (b, l) = LANE[INDEX];
            let [transport, base_e, base_c] = currents[b].map(|x| x[l]);
            q.ce.current(kcl, -q.sign * transport);
            q.be.current(kcl, -q.sign * base_e);
            if !q.diode() {
                q.bc.current(kcl, -q.sign * base_c);
            }
        });
    }

    #[cfg(target_arch = "x86_64")]
    #[inline(always)]
    fn curvature_batch<const B: usize>(
        &self,
        at: &[[f64; 2]; BJTS.len()],
        step: &[[f64; 2]; BJTS.len()],
        charge_g: f64,
    ) -> [[f64; 4]; 3] {
        let lanes = |x: &[[f64; 2]; BJTS.len()], j: usize| {
            Simd4::from_array(BATCH[B].map(|index| x[index][j]))
        };
        // The correction runs only when limiting left the evaluated
        // junction voltages unchanged, so the bend is at `at`.
        BATCHES[B]
            .quadratic_current(
                [lanes(at, 0), lanes(at, 1)],
                self.devices[B].bend.map(Simd4::from_array),
                [lanes(step, 0), lanes(step, 1)],
                charge_g,
            )
            .map(Simd4::to_array)
    }

    #[inline(always)]
    fn stamp_curvature<const INDEX: usize>(
        &self,
        volts: &Voltages,
        delta: &Voltages,
        charge_g: f64,
        kcl: &mut Voltages,
    ) {
        let q = BJTS[INDEX];
        let sign = q.sign;
        let [be, bc] = [sign * q.be.voltage(volts), sign * q.bc.voltage(volts)];
        let [de, dc] = [sign * q.be.voltage(delta), sign * q.bc.voltage(delta)];
        // The correction runs only when limiting left the evaluated
        // junction voltages unchanged, so the bend is at [be, bc].
        let bend = self.device::<INDEX>().bend;
        let [transport, base_e, base_c] =
            DEVICES[INDEX].quadratic_current([be, bc], bend, [de, dc], charge_g);
        q.ce.current(kcl, -sign * transport);
        q.be.current(kcl, -sign * base_e);
        if !q.diode() {
            q.bc.current(kcl, -sign * base_c);
        }
    }
    #[inline(always)]
    fn stamp_bjt<const INDEX: usize>(&self, a: &mut Matrix) {
        let q = BJTS[INDEX];
        let t = self.device::<INDEX>();
        let [transport_be, transport_bc] = t.d_transport;
        let [base_be, base_bc] = t.d_base;
        q.ce.slope(q.be, a, transport_be);
        q.be.slope(q.be, a, base_be);
        if !q.diode() {
            q.ce.slope(q.bc, a, transport_bc);
            q.bc.slope(q.bc, a, base_bc);
        }
    }
}

#[cfg(test)]
#[test]
fn linear_stamps_match_ordered_branch_walk_bit_for_bit() {
    use audivane_protocol::circuit::{SS_FEEDBACK_REFERENCE, SS_FEEDBACK_VINTAGE};
    let parts = if super::BUFFERED {
        SS_FEEDBACK_REFERENCE
    } else {
        SS_FEEDBACK_VINTAGE
    };
    for (rate, dc, damped) in [
        (192_000.0, false, false),
        (176_400.0, false, true),
        (96_000.0, true, false),
    ] {
        let step = Step::new(parts, 1.0 / rate, 0.125, dc, damped);
        for trial in 0..32 {
            let signal = |i: usize| ((trial * (i + 1)) as f64).sin();
            let point = Point {
                volts: std::array::from_fn(|i| 37.0 * signal(i)),
                current: std::array::from_fn(|i| 0.125 * signal(i + 3)),
                charge: [[0.0; 2]; BJTS.len()],
                draw: [0.0; 2],
            };
            let history = step.history(&point);
            let volts = std::array::from_fn(|i| 42.0 * signal(i + 7));
            let mut expected = [0.0; M];
            expected[SPEAKER] = signal(9);
            let mut actual = expected;
            step.stamp_linear(&mut actual, &volts, &history);
            let ev = Evaluation {
                kcl: actual,
                devices: [Junctions::ZERO; BATCH.len()],
                compliance: [0.0; 2],
            };
            let next = step.point_from_evaluation(volts, &history, &ev);
            for item in step.fixed {
                item.branch
                    .current(&mut expected, item.g * item.branch.voltage(&volts));
            }
            for (i, item) in step.reactive.iter().enumerate() {
                let old = item.history(item.branch.voltage(&point.volts), point.current[i]);
                assert_eq!(history.current[i].to_bits(), old.to_bits());
                let current = item.g * item.branch.voltage(&volts) + old;
                assert_eq!(next.current[i].to_bits(), current.to_bits());
                item.branch.current(&mut expected, current);
            }
            assert_eq!(actual.map(f64::to_bits), expected.map(f64::to_bits));
        }
    }
}

use super::super::solver::fast_math::Number;
use super::{
    BATCH, BIAS_BASE, BIAS_COLLECTOR, BIAS_TOP, BJTS, Connection, DEVICES, DIFF_E_FB, DIFF_E_IN,
    DRIVER_N_BASE, DRIVER_N_EMITTER, DRIVER_P_BASE, DRIVER_P_EMITTER, EN, EP, FEEDBACK, GROUND,
    INPUT, LANE, M, MILLER_IN, MIRROR_EN, MIRROR_EP, NEG, OUT, POS, Parts, SOURCE, SPEAKER, TAIL,
    VAS, VAS_BUFFER, Vector, Voltages, components::*, matrix::Matrix,
};
#[cfg(target_arch = "x86_64")]
use super::{BATCHES, Simd4};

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

pub(super) const FIXED: [Connection; 16] = [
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
        let resistance = [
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
        ];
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
                let p_miller = p.miller_pf * super::super::research::build().miller_scale;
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
        for item in &self.fixed {
            item.branch
                .current(&mut result.kcl, item.g * item.branch.voltage(volts));
        }
        for (item, history) in self.reactive.iter().zip(history.current) {
            item.branch.current(
                &mut result.kcl,
                item.g * item.branch.voltage(volts) + history,
            );
        }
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
            result.bjt::<0>(volts, history, self.charge_g, limits);
            result.bjt::<1>(volts, history, self.charge_g, limits);
            result.bjt::<2>(volts, history, self.charge_g, limits);
            result.bjt::<3>(volts, history, self.charge_g, limits);
            result.bjt::<4>(volts, history, self.charge_g, limits);
            result.bjt::<5>(volts, history, self.charge_g, limits);
            result.bjt::<6>(volts, history, self.charge_g, limits);
            result.bjt::<7>(volts, history, self.charge_g, limits);
            result.bjt::<8>(volts, history, self.charge_g, limits);
            result.bjt::<9>(volts, history, self.charge_g, limits);
            result.bjt::<10>(volts, history, self.charge_g, limits);
        }
        result
    }

    pub(super) fn jacobian(&self, ev: &Evaluation) -> Matrix {
        let mut a = self.linear_matrix;
        *a.at_mut(TAIL, TAIL) += ev.compliance[0];
        *a.at_mut(BIAS_TOP, BIAS_TOP) += ev.compliance[1];
        ev.stamp_bjt::<0>(&mut a);
        ev.stamp_bjt::<1>(&mut a);
        ev.stamp_bjt::<2>(&mut a);
        ev.stamp_bjt::<3>(&mut a);
        ev.stamp_bjt::<4>(&mut a);
        ev.stamp_bjt::<5>(&mut a);
        ev.stamp_bjt::<6>(&mut a);
        ev.stamp_bjt::<7>(&mut a);
        ev.stamp_bjt::<8>(&mut a);
        ev.stamp_bjt::<9>(&mut a);
        ev.stamp_bjt::<10>(&mut a);
        a
    }

    #[inline]
    pub(super) fn history(&self, state: &Point) -> History {
        History {
            current: std::array::from_fn(|i| {
                let item = self.reactive[i];
                item.history(item.branch.voltage(&state.volts), state.current[i])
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
            item.g * item.branch.voltage(&volts) + history.current[i]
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

/// Repeat a statement for each transistor index as a constant.
macro_rules! each_bjt {
    ($index:ident => $body:expr) => {{
        each_bjt!(@ $index => $body; 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10)
    }};
    (@ $index:ident => $body:expr; $($i:literal),*) => {{
        $({
            const $index: usize = $i;
            $body;
        })*
    }};
}

/// Each transistor's two junction voltages (base-emitter, base-collector).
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
        let [be, bc] =
            [0, 1].map(|j| Simd4::from_array(BATCH[B].map(|index| voltages[index][1][j])));
        self.devices[B] = BATCHES[B].eval(be, bc, charge_g).map(Simd4::to_array);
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
        let voltages = [
            Self::junction_voltages::<0>(volts, limits),
            Self::junction_voltages::<1>(volts, limits),
            Self::junction_voltages::<2>(volts, limits),
            Self::junction_voltages::<3>(volts, limits),
            Self::junction_voltages::<4>(volts, limits),
            Self::junction_voltages::<5>(volts, limits),
            Self::junction_voltages::<6>(volts, limits),
            Self::junction_voltages::<7>(volts, limits),
            Self::junction_voltages::<8>(volts, limits),
            Self::junction_voltages::<9>(volts, limits),
            Self::junction_voltages::<10>(volts, limits),
        ];
        const { assert!(BATCH.len() == 3) };
        self.eval_batch::<0>(&voltages, charge_g);
        self.eval_batch::<1>(&voltages, charge_g);
        self.eval_batch::<2>(&voltages, charge_g);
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
            self.stamp_curvature::<0>(volts, displacement, charge_g, &mut kcl);
            self.stamp_curvature::<1>(volts, displacement, charge_g, &mut kcl);
            self.stamp_curvature::<2>(volts, displacement, charge_g, &mut kcl);
            self.stamp_curvature::<3>(volts, displacement, charge_g, &mut kcl);
            self.stamp_curvature::<4>(volts, displacement, charge_g, &mut kcl);
            self.stamp_curvature::<5>(volts, displacement, charge_g, &mut kcl);
            self.stamp_curvature::<6>(volts, displacement, charge_g, &mut kcl);
            self.stamp_curvature::<7>(volts, displacement, charge_g, &mut kcl);
            self.stamp_curvature::<8>(volts, displacement, charge_g, &mut kcl);
            self.stamp_curvature::<9>(volts, displacement, charge_g, &mut kcl);
            self.stamp_curvature::<10>(volts, displacement, charge_g, &mut kcl);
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
        const { assert!(BATCH.len() == 3) };
        let currents = [
            self.curvature_batch::<0>(&at, &step, charge_g),
            self.curvature_batch::<1>(&at, &step, charge_g),
            self.curvature_batch::<2>(&at, &step, charge_g),
        ];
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

//! Gummel-Poon transport with Early effect, high-injection roll-off and
//! junction charge. Saturation is a forward-biased BC junction with
//! reverse transport and charge. Each junction carries diffusion charge
//! and a voltage-dependent depletion charge; the solver integrates charge.

#[cfg(target_arch = "x86_64")]
use super::super::solver::fast_math::{JUNCTION_CUTOFF, PowerLanes};
use super::super::solver::fast_math::{Number, PowerTable};
#[cfg(target_arch = "x86_64")]
use crate::math::simd::Simd4;

/// Forward-bias coefficient of the depletion capacitance (SPICE `FC`).
/// Above `FC * vj` the capacitance continues as its tangent line.
const FC: f64 = 0.5;

/// A junction's depletion charge, `cj`, `vj` and `m` as in SPICE.
#[derive(Clone, Copy, Debug)]
pub(super) struct Depletion {
    cj: f64,
    vj: f64,
    m: f64,
    // (1 - FC)^(1 + m), precomputed and checked by a test.
    f2: f64,
    power: &'static PowerTable,
}

// All depletion exponents are fixed by the device models.
macro_rules! depletion {
    ($cj:expr, $vj:expr, $m:expr, $f2:expr) => {{
        static POWER: PowerTable = PowerTable::new(-$m);
        Depletion {
            cj: $cj,
            vj: $vj,
            m: $m,
            f2: $f2,
            power: &POWER,
        }
    }};
}

impl Depletion {
    /// The evaluation constants of this junction.
    pub(super) const fn lanes(self) -> DepletionLanes {
        let q_scale = self.cj * self.vj / (1.0 - self.m);
        DepletionLanes {
            knee: FC * self.vj,
            vj: self.vj,
            cj: self.cj,
            slope: self.cj / self.f2,
            f3: 1.0 - FC * (1.0 + self.m),
            half_m_vj: 0.5 * self.m / self.vj,
            m_vj: self.m / self.vj,
            // (1 - FC)^(1 - m) = (1 - FC)^2 / f2.
            q_knee: q_scale * (1.0 - (1.0 - FC) * (1.0 - FC) / self.f2),
            q_scale,
            bend_high: self.cj / self.f2 * self.m / self.vj,
            power: self.power,
        }
    }
}

/// A junction's depletion charge with its constants precomputed, for one
/// device (`f64`) or four (`Simd4`).
#[derive(Clone, Copy, Debug)]
pub(super) struct DepletionLanes<T: Number = f64> {
    knee: T,
    vj: T,
    cj: T,
    slope: T,
    f3: T,
    half_m_vj: T,
    m_vj: T,
    q_knee: T,
    q_scale: T,
    bend_high: T,
    power: T::Power,
}

/// Four lanes from four devices' values.
#[cfg(target_arch = "x86_64")]
macro_rules! gather {
    ($lanes:ident.$field:ident) => {
        Simd4::from_array([
            $lanes[0].$field,
            $lanes[1].$field,
            $lanes[2].$field,
            $lanes[3].$field,
        ])
    };
}

#[cfg(target_arch = "x86_64")]
impl DepletionLanes<Simd4> {
    const fn gather(lanes: [DepletionLanes; 4]) -> Self {
        Self {
            knee: gather!(lanes.knee),
            vj: gather!(lanes.vj),
            cj: gather!(lanes.cj),
            slope: gather!(lanes.slope),
            f3: gather!(lanes.f3),
            half_m_vj: gather!(lanes.half_m_vj),
            m_vj: gather!(lanes.m_vj),
            q_knee: gather!(lanes.q_knee),
            q_scale: gather!(lanes.q_scale),
            bend_high: gather!(lanes.bend_high),
            power: PowerLanes::new([
                lanes[0].power,
                lanes[1].power,
                lanes[2].power,
                lanes[3].power,
            ]),
        }
    }
}

impl<T: Number> DepletionLanes<T> {
    /// The charge above the knee, relative to the knee, and its
    /// capacitance.
    #[inline(always)]
    fn linear(&self, high: T) -> (T, T) {
        let excess = high - self.knee;
        let q = self.slope * (self.f3 * excess + self.half_m_vj * excess * (high + self.knee));
        (q, self.slope * (self.f3 + self.m_vj * high))
    }

    /// The junction charge and its capacitance at `v`.
    #[inline(always)]
    pub(super) fn charge(&self, v: T) -> (T, T) {
        let knee = self.knee;
        if (-v).all_lt(-knee) {
            // Every lane is past the knee (a conducting junction): the
            // depletion part is constant there, so skip its power law.
            let (q_high, c_high) = self.linear(v);
            return (self.q_knee + q_high, c_high);
        }
        // Below the knee: Q = cj vj (1 - (1 - v/vj)^(1-m)) / (1 - m).
        let low = v.min(knee);
        let ratio = T::splat(1.0) - low / self.vj;
        // The power's 1e-13 relative bound gives a charge error below 7e-20 C
        // per junction (cj * vj / (1 - m) * ratio^(1 - m) * 1e-13).
        // At 768 kHz with quarter-step retries, even counting the current
        // and stored charge errors gives less than 5e-13 A per junction,
        // well below the strict 5e-9 A nodal residual tolerance.
        let power = ratio.depletion_power(self.power);
        let c_low = self.cj * power;
        let q_low = self.q_scale * (T::splat(1.0) - ratio * power);
        if v.all_lt(knee) {
            return (q_low, c_low);
        }
        // Above the knee the capacitance is linear in v.
        let (q_high, c_high) = self.linear(v.max(knee));
        (q_low + q_high, v.lt_select(knee, c_low, c_high))
    }

    /// Evaluate the capacitance slope only when a second-order step uses
    /// it. The solve supplies the same unlimited voltage and capacitance.
    #[inline(always)]
    pub(super) fn bend(&self, v: T, capacitance: T) -> T {
        let knee = self.knee;
        if (-v).all_lt(-knee) {
            return self.bend_high;
        }
        let ratio = T::splat(1.0) - v.min(knee) / self.vj;
        let low = capacitance * self.m_vj / ratio;
        v.lt_select(knee, low, self.bend_high)
    }
}

#[derive(Clone, Copy, Debug)]
pub(in crate::harmonics::circuit) struct Bjt {
    is: f64,
    nvt: f64,
    // SPICE critical voltage, nvt * ln(nvt / (sqrt(2) * is)).
    vcrit: f64,
    pub(in crate::harmonics::circuit) bf: f64,
    br: f64,
    va: f64,
    // Forward high-injection knee current (SPICE `IKF`).
    ikf: f64,
    tf: f64,
    tr: f64,
    je: Depletion,
    jc: Depletion,
    bv: f64,
}

// Saturation, Vbe and hFE in the working range fit the onsemi datasheets
// MPSA05/D, MJE15032/D and NJW0281/D at room temperature; Tf is about
// 1/(2 pi fT). IKF and the depletion charges come from the onsemi
// (Symmetry MODPEX) SPICE cards for MPSA06, MPSA56, MJE15032/3 and
// NJW0281G/NJW0302G, checked against the datasheet curves: MPSA05/06 hFE
// falls to about a quarter of its peak at 500 mA (Fig. 10), and Cibo and
// Cobo match Fig. 4 within the chart resolution. The MPSA55/56 card's
// emitter capacitance is a third of the published Cibo (Fig. 5), so that
// junction is fitted to the chart instead. Small-signal Tr reproduces the
// storage time charts (Figs. 6 and 7, IB1 = IB2 = IC/10): about 1 us at
// 10 to 20 mA. The cards' 100 ns Tr is their generator default; the
// driver and power values are estimates. Early, reverse gain and BE
// breakdown are engineering estimates.
pub(super) const SMALL_N_FAST: Bjt = Bjt {
    tr: 35e-9,
    ..SMALL_N
};

pub(in crate::harmonics::circuit) const SMALL_N: Bjt = Bjt {
    is: 1.1e-13,
    vcrit: 0.671893656145,
    nvt: 0.026,
    bf: 150.0,
    br: 4.0,
    va: 100.0,
    ikf: 0.19,
    tf: 0.8e-9,
    tr: 400e-9,
    je: depletion!(55.5e-12, 0.578, 0.313, 0.4024830688105609),
    jc: depletion!(17.6e-12, 0.4, 0.285, 0.4103708044052492),
    bv: 4.0,
};
pub(in crate::harmonics::circuit) const SMALL_P: Bjt = Bjt {
    ikf: 0.33,
    tf: 1.5e-9,
    tr: 350e-9,
    je: depletion!(105e-12, 0.75, 0.40, 0.37892914162759955),
    jc: depletion!(42e-12, 0.4, 0.352, 0.3917485934746704),
    ..SMALL_N
};
pub(in crate::harmonics::circuit) const DRIVER_N: Bjt = Bjt {
    is: 2.0e-12,
    vcrit: 0.620443312167,
    nvt: 0.027,
    bf: 110.0,
    br: 4.0,
    va: 85.0,
    ikf: 9.2,
    tf: 5.0e-9,
    tr: 75e-9,
    je: depletion!(3.06e-9, 0.648, 0.353, 0.3914771481282714),
    jc: depletion!(300e-12, 0.6, 0.41, 0.37631168685276684),
    bv: 5.0,
};
pub(in crate::harmonics::circuit) const DRIVER_P: Bjt = Bjt {
    is: 2.2e-12,
    vcrit: 0.617869937312,
    bf: 105.0,
    ikf: 1.9,
    ..DRIVER_N
};
pub(in crate::harmonics::circuit) const POWER_N: Bjt = Bjt {
    is: 1.75e-11,
    vcrit: 0.583707484526,
    nvt: 0.028,
    bf: 145.0,
    br: 2.0,
    va: 100.0,
    ikf: 9.7,
    tf: 4.5e-9,
    tr: 100e-9,
    je: depletion!(3.67e-9, 0.748, 0.85, 0.2773923680169612),
    jc: depletion!(500e-12, 0.95, 0.271, 0.4143724522439961),
    bv: 5.0,
};
pub(in crate::harmonics::circuit) const POWER_P: Bjt = Bjt {
    is: 1.9e-11,
    vcrit: 0.581404817775,
    bf: 145.0,
    ikf: 6.4,
    je: depletion!(2.15e-9, 0.4, 0.376, 0.38528555417920396),
    jc: depletion!(500e-12, 0.95, 0.252, 0.41986574647207014),
    ..POWER_N
};

/// A transistor's constants for one device (`f64`) or four (`Simd4`),
/// with the derived values precomputed.
#[derive(Clone, Copy, Debug)]
pub(in crate::harmonics::circuit) struct BjtLanes<T: Number = f64> {
    is: T,
    nvt: T,
    nvt40: T,
    bf: T,
    br: T,
    inv_bf: T,
    inv_br: T,
    va: T,
    neg_inv_va: T,
    ikf: T,
    quarter_ikf: T,
    tf: T,
    tr: T,
    bv: T,
    je: DepletionLanes<T>,
    jc: DepletionLanes<T>,
}

#[cfg(target_arch = "x86_64")]
impl BjtLanes<Simd4> {
    /// Reference has [Q2,Q3,Q4,Q5] and [Q8,Q9,Q10,Q10]. Borrow the
    /// duplicate forward lane for Q2's BC exponential. Keep the original
    /// batches for depletion charge, including their all-lane knee tests.
    #[inline(always)]
    pub(super) fn eval_mirror_pair(
        &self,
        output: &Self,
        [be, bc]: [Simd4; 2],
        [obe, obc]: [Simd4; 2],
        charge_g: f64,
    ) -> [Junctions<Simd4>; 2] {
        let pack = |out: Simd4, mirror: Simd4| {
            let [a, b, c, _] = out.to_array();
            Simd4::from_array([a, b, c, mirror.to_array()[0]])
        };
        let (f, gf) = Simd4::junction(
            pack(output.is, self.is),
            pack(output.nvt, self.nvt),
            pack(obe, bc),
        );
        let unpack = |values: Simd4| {
            let [a, b, c, r] = values.to_array();
            (Simd4::from_array([a, b, c, c]), r)
        };
        let (of, r2) = unpack(f);
        let (ogf, gr2) = unpack(gf);
        // Q3 is diode-connected. Only Q4 and Q5 need cutoff checks.
        let [_, diode, _, _] = bc.to_array();
        let [_, is3, is4, is5] = self.is.to_array();
        let [_, nvt3, _, _] = self.nvt.to_array();
        let [_, _, x4, x5] = (bc / self.nvt).to_array();
        let reverse = if diode == 0.0 && x4 < JUNCTION_CUTOFF && x5 < JUNCTION_CUTOFF {
            (
                Simd4::from_array([r2, 0.0, -is4, -is5]),
                Simd4::from_array([gr2, is3 / nvt3, 0.0, 0.0]),
            )
        } else {
            Simd4::junction(self.is, self.nvt, bc)
        };
        [
            self.eval_junctions(
                be,
                bc,
                charge_g,
                Simd4::junction(self.is, self.nvt, be),
                reverse,
            ),
            output.eval_junctions(
                obe,
                obc,
                charge_g,
                (of, ogf),
                Simd4::junction(output.is, output.nvt, obc),
            ),
        ]
    }

    /// Four devices evaluated together.
    pub(super) const fn gather(lanes: [BjtLanes; 4]) -> Self {
        Self {
            is: gather!(lanes.is),
            nvt: gather!(lanes.nvt),
            nvt40: gather!(lanes.nvt40),
            bf: gather!(lanes.bf),
            br: gather!(lanes.br),
            inv_bf: gather!(lanes.inv_bf),
            inv_br: gather!(lanes.inv_br),
            va: gather!(lanes.va),
            neg_inv_va: gather!(lanes.neg_inv_va),
            ikf: gather!(lanes.ikf),
            quarter_ikf: gather!(lanes.quarter_ikf),
            tf: gather!(lanes.tf),
            tr: gather!(lanes.tr),
            bv: gather!(lanes.bv),
            je: DepletionLanes::gather([lanes[0].je, lanes[1].je, lanes[2].je, lanes[3].je]),
            jc: DepletionLanes::gather([lanes[0].jc, lanes[1].jc, lanes[2].jc, lanes[3].jc]),
        }
    }
}

impl<T: Number> BjtLanes<T> {
    #[inline(always)]
    pub(in crate::harmonics::circuit) fn eval(&self, be: T, bc: T, charge_g: f64) -> Junctions<T> {
        self.eval_junctions(
            be,
            bc,
            charge_g,
            T::junction(self.is, self.nvt, be),
            T::junction(self.is, self.nvt, bc),
        )
    }

    #[inline(always)]
    fn eval_junctions(
        &self,
        be: T,
        bc: T,
        charge_g: f64,
        (f, gf): (T, T),
        (r, gr): (T, T),
    ) -> Junctions<T> {
        // Modulate transport by the collector depletion region.
        let early = T::splat(1.0) - bc.min(T::ZERO) / self.va;
        let d_early = bc.below(0.0, self.neg_inv_va, T::ZERO);
        // Gummel-Poon high injection: qb = (1 + sqrt(1 + 4 If/IKF)) / 2.
        let root = (T::splat(1.0) + f / self.quarter_ikf).max(T::ZERO).sqrt();
        let inverse_qb = T::splat(2.0) / (T::splat(1.0) + root);
        let net = f - r;
        let d_qb = gf / (root * self.ikf);
        // Reverse BE avalanche prevents unrealistic voltages on the off
        // input transistor during a sustained overload.
        let excess = (-be - self.bv).max(T::ZERO);
        let avalanche = excess * excess * T::splat(0.001);
        let (qe, ce) = self.je.charge(be);
        let (qc, cc) = self.jc.charge(bc);
        let q = [self.tf * f + qe, self.tr * r + qc];
        let cg = T::splat(charge_g);
        Junctions {
            transport: early * net * inverse_qb,
            d_transport: [
                early * inverse_qb * (gf - net * inverse_qb * d_qb),
                (d_early * net - early * gr) * inverse_qb,
            ],
            base: [f / self.bf - avalanche + cg * q[0], r / self.br + cg * q[1]],
            d_base: [
                gf * (self.inv_bf + cg * self.tf) + cg * ce + T::splat(0.002) * excess,
                gr * (self.inv_br + cg * self.tr) + cg * cc,
            ],
            charge: q,
            bend: Bend {
                f,
                gf,
                r,
                gr,
                root,
                capacitance: [ce, cc],
            },
        }
    }

    /// Second-order change in transport, base-emitter and base-collector
    /// currents for a displacement of the two junction voltages, including
    /// the high-injection and depletion curvature.
    #[inline(always)]
    pub(super) fn quadratic_current(
        &self,
        [be, bc]: [T; 2],
        bend: Bend<T>,
        [de, dc]: [T; 2],
        charge_g: f64,
    ) -> [T; 3] {
        let Bend {
            f,
            gf,
            r,
            gr,
            root,
            capacitance: [ce, cc],
        } = bend;
        // The junction continues linearly above 40 thermal voltages.
        let f2 = be.lt_select(self.nvt40, gf / self.nvt, T::ZERO);
        let r2 = bc.lt_select(self.nvt40, gr / self.nvt, T::ZERO);
        let early = T::splat(1.0) - bc.min(T::ZERO) / self.va;
        let d_early = bc.below(0.0, self.neg_inv_va, T::ZERO);
        // 1/qb = 2 / (1 + s), s = sqrt(1 + 4 If/IKF), and its first two
        // derivatives in If.
        let one_plus = T::splat(1.0) + root;
        let inverse_qb = T::splat(2.0) / one_plus;
        let ikf = self.ikf;
        let slope = -T::splat(4.0) / (ikf * root * one_plus * one_plus);
        let ds = T::splat(2.0) / (ikf * root);
        let bend = T::splat(4.0) * ds * (T::splat(1.0) + T::splat(3.0) * root)
            / (ikf * root * root * one_plus * one_plus * one_plus);
        let net = f - r;
        let forward_gain = inverse_qb + net * slope;
        let t_ee = early * (f2 * forward_gain + gf * gf * (T::splat(2.0) * slope + net * bend));
        let t_ec = d_early * gf * forward_gain - early * gf * gr * slope;
        let t_cc = -(T::splat(2.0) * d_early * gr + early * r2) * inverse_qb;
        let bend_e = self.je.bend(be, ce);
        let bend_c = self.jc.bend(bc, cc);
        let half = T::splat(0.5);
        let cg = T::splat(charge_g);
        [
            half * t_ee * de * de + t_ec * de * dc + half * t_cc * dc * dc,
            half * de * de * (f2 * (self.inv_bf + cg * self.tf) + cg * bend_e)
                - be.lt_select(-self.bv, de * de * T::splat(0.001), T::ZERO),
            half * dc * dc * (r2 * (self.inv_br + cg * self.tr) + cg * bend_c),
        ]
    }
}

#[derive(Clone, Copy)]
#[cfg_attr(test, derive(Debug, PartialEq))]
pub(in crate::harmonics::circuit) struct Junctions<T> {
    pub transport: T,
    pub d_transport: [T; 2],
    pub base: [T; 2],
    pub d_base: [T; 2],
    pub charge: [T; 2],
    pub bend: Bend<T>,
}

/// The values an evaluation shares with the second-order step at the same
/// point: junction currents and slopes, the high-injection root and the
/// depletion capacitances.
#[derive(Clone, Copy)]
#[cfg_attr(test, derive(Debug, PartialEq))]
pub(in crate::harmonics::circuit) struct Bend<T> {
    f: T,
    gf: T,
    r: T,
    gr: T,
    root: T,
    capacitance: [T; 2],
}

impl<T: Copy> Junctions<T> {
    /// Apply `f` to every value, for example to take one lane.
    #[inline(always)]
    pub(super) fn map<U>(&self, f: impl Fn(T) -> U) -> Junctions<U> {
        Junctions {
            transport: f(self.transport),
            d_transport: self.d_transport.map(&f),
            base: self.base.map(&f),
            d_base: self.d_base.map(&f),
            charge: self.charge.map(&f),
            bend: self.bend.map(f),
        }
    }
}

impl Junctions<[f64; 4]> {
    pub(super) const ZERO: Self = Self {
        transport: [0.0; 4],
        d_transport: [[0.0; 4]; 2],
        base: [[0.0; 4]; 2],
        d_base: [[0.0; 4]; 2],
        charge: [[0.0; 4]; 2],
        bend: Bend {
            f: [0.0; 4],
            gf: [0.0; 4],
            r: [0.0; 4],
            gr: [0.0; 4],
            root: [0.0; 4],
            capacitance: [[0.0; 4]; 2],
        },
    };

    /// Store one device's values in lane `l`.
    #[inline(always)]
    pub(super) fn set_lane(&mut self, l: usize, t: &Junctions<f64>) {
        self.transport[l] = t.transport;
        for j in 0..2 {
            self.d_transport[j][l] = t.d_transport[j];
            self.base[j][l] = t.base[j];
            self.d_base[j][l] = t.d_base[j];
            self.charge[j][l] = t.charge[j];
            self.bend.capacitance[j][l] = t.bend.capacitance[j];
        }
        self.bend.f[l] = t.bend.f;
        self.bend.gf[l] = t.bend.gf;
        self.bend.r[l] = t.bend.r;
        self.bend.gr[l] = t.bend.gr;
        self.bend.root[l] = t.bend.root;
    }
}

impl<T: Copy> Bend<T> {
    #[inline(always)]
    pub(super) fn map<U>(&self, f: impl Fn(T) -> U) -> Bend<U> {
        Bend {
            f: f(self.f),
            gf: f(self.gf),
            r: f(self.r),
            gr: f(self.gr),
            root: f(self.root),
            capacitance: self.capacitance.map(f),
        }
    }
}

impl Bjt {
    /// The device with depletion or diffusion charge removed (research
    /// charge ablations).
    #[cfg(feature = "classab-research-solver")]
    #[inline]
    pub(super) fn without_charge(mut self, depletion: bool, diffusion: bool) -> Self {
        if !depletion {
            self.je.cj = 0.0;
            self.jc.cj = 0.0;
        }
        if !diffusion {
            self.tf = 0.0;
            self.tr = 0.0;
        }
        self
    }

    /// The evaluation constants of this device.
    pub(in crate::harmonics::circuit) const fn lanes(self) -> BjtLanes {
        BjtLanes {
            is: self.is,
            nvt: self.nvt,
            nvt40: 40.0 * self.nvt,
            bf: self.bf,
            br: self.br,
            inv_bf: self.bf.recip(),
            inv_br: self.br.recip(),
            va: self.va,
            neg_inv_va: -self.va.recip(),
            ikf: self.ikf,
            quarter_ikf: 0.25 * self.ikf,
            tf: self.tf,
            tr: self.tr,
            bv: self.bv,
            je: self.je.lanes(),
            jc: self.jc.lanes(),
        }
    }

    pub(super) fn critical_voltage(self) -> f64 {
        self.vcrit
    }

    pub(in crate::harmonics::circuit) fn thermal_voltage(self) -> f64 {
        self.nvt
    }

    pub(in crate::harmonics::circuit) fn saturation_current(self) -> f64 {
        self.is
    }

    /// Bound a proposed increase of a conducting PN junction by its
    /// logarithmic voltage response to a linear current increment.
    #[inline]
    pub(super) fn limit(self, old: f64, voltage: f64) -> f64 {
        limit_junction(old, voltage, self.nvt, self.vcrit)
    }
}

#[inline]
pub(super) fn limit_junction(old: f64, voltage: f64, nvt: f64, critical: f64) -> f64 {
    if voltage > critical && (voltage - old).abs() > 2.0 * nvt {
        if old > 0.0 {
            let change = (voltage - old) / nvt;
            if change > -1.0 {
                old + nvt * change.ln_1p()
            } else {
                critical
            }
        } else {
            nvt * (voltage / nvt).ln()
        }
    } else {
        voltage
    }
}

pub(super) const SOURCE_GO: f64 = 1.0 / 20e6;

/// The finite output conductance and forward collector junction of a
/// high-side BJT current source. The reference and emitter resistor set
/// `standing`; compliance depends on the drop across that resistor.
#[inline]
pub(super) fn current_source<T: Number>(headroom: T, standing: f64, emitter_r: f64) -> (T, T) {
    let v = T::splat(0.12 + standing * emitter_r) - headroom;
    let (reverse, g) = T::junction(T::splat(standing), T::splat(0.04), v);
    (
        -reverse + T::splat(SOURCE_GO) * (headroom - T::splat(37.0)),
        g + T::splat(SOURCE_GO),
    )
}

impl Bjt {
    /// The high-injection base charge at an unmodulated collector current
    /// `i = If / qb`: qb = (1 + sqrt(1 + 4 If/IKF)) / 2 = 1 + i/IKF.
    fn base_charge(self, i: f64) -> f64 {
        1.0 + i.max(0.0) / self.ikf
    }

    /// The forward junction voltage for an emitter current `i`.
    pub(super) fn forward_voltage(self, i: f64, cb: f64, charge_g: f64) -> f64 {
        let i = i.max(0.0);
        let early = 1.0 + cb.max(0.0) / self.va;
        let extra = self.bf.recip() + charge_g * self.tf;
        let mut forward = i / (early + extra);
        for _ in 0..2 {
            let qb = 0.5 * (1.0 + (1.0 + 4.0 * forward / self.ikf).sqrt());
            forward = i / (early / qb + extra);
        }
        self.nvt * (forward / self.is).ln_1p()
    }

    /// The forward current gain at collector current `i`.
    pub(super) fn gain(self, cb: f64, i: f64) -> f64 {
        let early = 1.0 + cb.max(0.0) / self.va;
        self.bf * early / self.base_charge(i / early)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn depletion_charge_is_continuous_and_its_slope_is_the_capacitance() {
        for model in [SMALL_N, SMALL_P, DRIVER_N, DRIVER_P, POWER_N, POWER_P] {
            for junction in [model.je, model.jc] {
                let mut v = -70.0;
                while v < 1.2 {
                    let h = 1e-6;
                    let junction = junction.lanes();
                    let (q0, c) = junction.charge(v);
                    let bend = junction.bend(v, c);
                    let (q1, c1) = junction.charge(v + h);
                    let (qm, cm) = junction.charge(v - h);
                    let slope = (q1 - qm) / (2.0 * h);
                    assert!(
                        (slope - c).abs() <= 1e-6 * c.abs() + 1e-18,
                        "{junction:?} at {v}: {slope} vs {c}"
                    );
                    let c_slope = (c1 - cm) / (2.0 * h);
                    assert!(
                        (c_slope - bend).abs() <= 1e-5 * bend.abs() + 1e-18,
                        "{junction:?} at {v}: {c_slope} vs {bend}"
                    );
                    assert!(q1 > q0);
                    v += 0.013;
                }
            }
        }
        // The conducting fast path joins the power law at the knee.
        for model in [SMALL_N, SMALL_P, DRIVER_N, DRIVER_P, POWER_N, POWER_P] {
            for junction in [model.je, model.jc] {
                let knee = FC * junction.vj;
                let junction = junction.lanes();
                let (below, c_below) = junction.charge(knee - 1e-9);
                let bend_below = junction.bend(knee - 1e-9, c_below);
                let (above, c_above) = junction.charge(knee + 1e-9);
                let bend_above = junction.bend(knee + 1e-9, c_above);
                assert!(
                    (above - below - 2e-9 * c_above).abs() <= 1e-12 * above.abs(),
                    "{junction:?}: {below:e} {above:e} {c_above:e}"
                );
                assert!((c_above - c_below).abs() <= 1e-6 * c_above);
                assert!((bend_above - bend_below).abs() <= 1e-6 * bend_above);
            }
        }
        // Zero-bias capacitance is cj.
        assert!((SMALL_N.jc.lanes().charge(0.0).1 - 17.6e-12).abs() < 1e-18);
    }

    #[test]
    fn depletion_power_stays_within_its_relative_error_bound() {
        let check = |input: f64, exponent, actual: f64| {
            let expected = input.powf(exponent);
            let error = (actual / expected - 1.0).abs();
            assert!(
                error < 1e-13,
                "{input}^{exponent}: relative error {error:e}, got {actual:e}"
            );
        };
        for model in [SMALL_N, SMALL_P, DRIVER_N, DRIVER_P, POWER_N, POWER_P] {
            for junction in [model.je, model.jc] {
                let exponent = -junction.m;
                for k in -1..=11 {
                    for bin in 0..128 {
                        for j in 0..=32 {
                            let x =
                                2.0_f64.powi(k) * (1.0 + (bin as f64 + j as f64 / 32.0) / 128.0);
                            for x in [x.next_down(), x, x.next_up()] {
                                check(x, exponent, x.depletion_power(junction.power));
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn quadratic_currents_match_the_second_order_remainder() {
        for model in [SMALL_N, SMALL_P, DRIVER_N, POWER_N] {
            for (be, bc) in [
                (0.6, -10.0),
                (0.75, 0.6),
                (0.85, 0.2),
                (0.3, -0.4),
                (0.7, -0.1),
            ] {
                let cg = 2e5;
                let model = model.lanes();
                let j = model.eval(be, bc, cg);
                for (de, dc) in [(2e-4, 0.0), (0.0, 2e-4), (1.5e-4, -1e-4)] {
                    let k = model.eval(be + de, bc + dc, cg);
                    let remainder = [
                        k.transport - j.transport - j.d_transport[0] * de - j.d_transport[1] * dc,
                        k.base[0] - j.base[0] - j.d_base[0] * de,
                        k.base[1] - j.base[1] - j.d_base[1] * dc,
                    ];
                    let quadratic = model.quadratic_current([be, bc], j.bend, [de, dc], cg);
                    for (r, q) in remainder.into_iter().zip(quadratic) {
                        // The third-order term bounds the agreement.
                        let scale = (j.transport.abs() + j.base[0].abs() + j.base[1].abs()) * 1e-9;
                        assert!(
                            (r - q).abs() <= 0.02 * r.abs() + scale + 1e-15,
                            "{be} {bc} {de} {dc}: {r} vs {q}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn transport_derivatives_match_finite_differences() {
        for model in [SMALL_N, SMALL_P, DRIVER_N, POWER_N] {
            for (be, bc) in [
                (0.6, -10.0),
                (0.75, 0.6),
                (0.85, 0.2),
                (0.3, -0.4),
                (-2.0, -30.0),
            ] {
                let h = 1e-7;
                let at = |be: f64, bc: f64| model.lanes().eval(be, bc, 2e5);
                let j = at(be, bc);
                let d_be = (at(be + h, bc).transport - at(be - h, bc).transport) / (2.0 * h);
                let d_bc = (at(be, bc + h).transport - at(be, bc - h).transport) / (2.0 * h);
                let b_be = (at(be + h, bc).base[0] - at(be - h, bc).base[0]) / (2.0 * h);
                let b_bc = (at(be, bc + h).base[1] - at(be, bc - h).base[1]) / (2.0 * h);
                for (analytic, numeric) in [
                    (j.d_transport[0], d_be),
                    (j.d_transport[1], d_bc),
                    (j.d_base[0], b_be),
                    (j.d_base[1], b_bc),
                ] {
                    // Central differences cancel the junction currents.
                    let roundoff = 1e-7 * (j.d_transport[0].abs() + j.d_transport[1].abs());
                    assert!(
                        (analytic - numeric).abs() <= 1e-5 * numeric.abs() + roundoff + 1e-12,
                        "{be} {bc}: {analytic} vs {numeric}"
                    );
                }
            }
        }
    }
}

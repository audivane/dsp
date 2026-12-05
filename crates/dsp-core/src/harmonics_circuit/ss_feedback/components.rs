//! Gummel-Poon transport with Early effect, high-injection roll-off and
//! junction charge. Saturation is a forward-biased BC junction with
//! reverse transport and charge. Each junction carries diffusion charge
//! and a voltage-dependent depletion charge; the solver integrates charge.

use super::super::fast_math::{Number, PowerTable};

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
    /// The junction charge and its capacitance at `v`.
    #[inline(always)]
    fn charge<T: Number>(self, v: T) -> (T, T) {
        let knee = FC * self.vj;
        let slope = T::splat(self.cj / self.f2);
        let f3 = 1.0 - FC * (1.0 + self.m);
        let linear = |high: T| {
            let excess = high - T::splat(knee);
            let q = slope
                * (T::splat(f3) * excess
                    + T::splat(0.5 * self.m / self.vj) * excess * (high + T::splat(knee)));
            (
                q,
                slope * (T::splat(f3) + T::splat(self.m / self.vj) * high),
            )
        };
        if (-v).all_below(-knee) {
            // Every lane is past the knee (a conducting junction): the
            // depletion part is constant there, so skip its power law.
            // (1 - FC)^(1 - m) = (1 - FC)^2 / f2.
            let q_knee =
                self.cj * self.vj / (1.0 - self.m) * (1.0 - (1.0 - FC) * (1.0 - FC) / self.f2);
            let (q_high, c_high) = linear(v);
            return (T::splat(q_knee) + q_high, c_high);
        }
        // Below the knee: Q = cj vj (1 - (1 - v/vj)^(1-m)) / (1 - m).
        let low = v.min(T::splat(knee));
        let ratio = T::splat(1.0) - low.div_constant(self.vj);
        // The power's 1e-13 relative bound gives a charge error below 7e-20 C
        // per junction (cj * vj / (1 - m) * ratio^(1 - m) * 1e-13).
        // At 768 kHz with quarter-step retries, even counting the current
        // and stored charge errors gives less than 5e-13 A per junction,
        // well below the strict 5e-9 A nodal residual tolerance.
        let power = ratio.depletion_power(self.power, -self.m);
        let c_low = T::splat(self.cj) * power;
        let q_low = T::splat(self.cj * self.vj / (1.0 - self.m)) * (T::splat(1.0) - ratio * power);
        if v.all_below(knee) {
            return (q_low, c_low);
        }
        // Above the knee the capacitance is linear in v.
        let (q_high, c_high) = linear(v.max(T::splat(knee)));
        (q_low + q_high, v.below(knee, c_low, c_high))
    }

    /// Evaluate the capacitance slope only when a second-order step uses
    /// it. The solve supplies the same unlimited voltage and capacitance.
    #[inline(always)]
    fn bend<T: Number>(self, v: T, capacitance: T) -> T {
        let knee = FC * self.vj;
        let high = T::splat(self.cj / self.f2 * self.m / self.vj);
        if (-v).all_below(-knee) {
            return high;
        }
        let ratio = T::splat(1.0) - v.min(T::splat(knee)).div_constant(self.vj);
        let low = capacitance * T::splat(self.m / self.vj) / ratio;
        v.below(knee, low, high)
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Bjt {
    is: f64,
    nvt: f64,
    // SPICE critical voltage, nvt * ln(nvt / (sqrt(2) * is)).
    vcrit: f64,
    bf: f64,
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
pub(super) const SMALL_N: Bjt = Bjt {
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
pub(super) const SMALL_P: Bjt = Bjt {
    ikf: 0.33,
    tf: 1.5e-9,
    tr: 350e-9,
    je: depletion!(105e-12, 0.75, 0.40, 0.37892914162759955),
    jc: depletion!(42e-12, 0.4, 0.352, 0.3917485934746704),
    ..SMALL_N
};
pub(super) const DRIVER_N: Bjt = Bjt {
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
pub(super) const DRIVER_P: Bjt = Bjt {
    is: 2.2e-12,
    vcrit: 0.617869937312,
    bf: 105.0,
    ikf: 1.9,
    ..DRIVER_N
};
pub(super) const POWER_N: Bjt = Bjt {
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
pub(super) const POWER_P: Bjt = Bjt {
    is: 1.9e-11,
    vcrit: 0.581404817775,
    bf: 145.0,
    ikf: 6.4,
    je: depletion!(2.15e-9, 0.4, 0.376, 0.38528555417920396),
    jc: depletion!(500e-12, 0.95, 0.252, 0.41986574647207014),
    ..POWER_N
};

#[derive(Clone, Copy)]
pub(super) struct Junctions<T> {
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
pub(super) struct Bend<T> {
    f: T,
    gf: T,
    r: T,
    gr: T,
    root: T,
    capacitance: [T; 2],
}

impl<T: Number> Bend<T> {
    pub(super) fn zero() -> Self {
        Self {
            f: T::ZERO,
            gf: T::ZERO,
            r: T::ZERO,
            gr: T::ZERO,
            root: T::ZERO,
            capacitance: [T::ZERO; 2],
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

    #[inline]
    pub(super) fn eval<T: Number>(self, be: T, bc: T, charge_g: f64) -> Junctions<T> {
        let (f, gf) = T::junction(self.is, self.nvt, be);
        let (r, gr) = T::junction(self.is, self.nvt, bc);
        // Modulate transport by the collector depletion region.
        let early = T::splat(1.0) - bc.min(T::ZERO).div_constant(self.va);
        let d_early = bc.below(0.0, T::splat(-self.va.recip()), T::ZERO);
        // Gummel-Poon high injection: qb = (1 + sqrt(1 + 4 If/IKF)) / 2.
        let root = (T::splat(1.0) + f.div_constant(0.25 * self.ikf))
            .max(T::ZERO)
            .sqrt();
        let inverse_qb = T::splat(2.0) / (T::splat(1.0) + root);
        let net = f - r;
        let d_qb = gf / (root * T::splat(self.ikf));
        // Reverse BE avalanche prevents unrealistic voltages on the off
        // input transistor during a sustained overload.
        let excess = (-be - T::splat(self.bv)).max(T::ZERO);
        let avalanche = excess * excess * T::splat(0.001);
        let (qe, ce) = self.je.charge(be);
        let (qc, cc) = self.jc.charge(bc);
        let q = [T::splat(self.tf) * f + qe, T::splat(self.tr) * r + qc];
        let cg = T::splat(charge_g);
        Junctions {
            transport: early * net * inverse_qb,
            d_transport: [
                early * inverse_qb * (gf - net * inverse_qb * d_qb),
                (d_early * net - early * gr) * inverse_qb,
            ],
            base: [
                f.div_constant(self.bf) - avalanche + cg * q[0],
                r.div_constant(self.br) + cg * q[1],
            ],
            d_base: [
                gf * T::splat(self.bf.recip() + charge_g * self.tf)
                    + cg * ce
                    + T::splat(0.002) * excess,
                gr * T::splat(self.br.recip() + charge_g * self.tr) + cg * cc,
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
    pub(super) fn quadratic_current<T: Number>(
        self,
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
        let f2 = be.below(40.0 * self.nvt, gf.div_constant(self.nvt), T::ZERO);
        let r2 = bc.below(40.0 * self.nvt, gr.div_constant(self.nvt), T::ZERO);
        let early = T::splat(1.0) - bc.min(T::ZERO).div_constant(self.va);
        let d_early = bc.below(0.0, T::splat(-self.va.recip()), T::ZERO);
        // 1/qb = 2 / (1 + s), s = sqrt(1 + 4 If/IKF), and its first two
        // derivatives in If.
        let one_plus = T::splat(1.0) + root;
        let inverse_qb = T::splat(2.0) / one_plus;
        let ikf = T::splat(self.ikf);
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
            half * de * de * (f2 * T::splat(self.bf.recip() + charge_g * self.tf) + cg * bend_e)
                - be.below(-self.bv, de * de * T::splat(0.001), T::ZERO),
            half * dc * dc * (r2 * T::splat(self.br.recip() + charge_g * self.tr) + cg * bend_c),
        ]
    }

    pub(super) fn critical_voltage(self) -> f64 {
        self.vcrit
    }

    pub(super) fn thermal_voltage(self) -> f64 {
        self.nvt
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
    let (reverse, g) = T::junction(standing, 0.04, v);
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
    fn precomputed_depletion_constants_match_their_definitions() {
        for model in [SMALL_N, SMALL_P, DRIVER_N, DRIVER_P, POWER_N, POWER_P] {
            for junction in [model.je, model.jc] {
                let f2 = (1.0 - FC).powf(1.0 + junction.m);
                assert!((junction.f2 - f2).abs() < 1e-15, "{junction:?}");
            }
        }
    }

    #[test]
    fn depletion_charge_is_continuous_and_its_slope_is_the_capacitance() {
        for model in [SMALL_N, SMALL_P, DRIVER_N, DRIVER_P, POWER_N, POWER_P] {
            for junction in [model.je, model.jc] {
                let mut v = -70.0;
                while v < 1.2 {
                    let h = 1e-6;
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
        assert!((SMALL_N.jc.charge(0.0).1 - 17.6e-12).abs() < 1e-18);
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
                                check(x, exponent, x.depletion_power(junction.power, exponent));
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn high_injection_matches_the_published_gain_roll_off() {
        // MPSA05/06 hFE falls to about a quarter of its 10 mA value at
        // 500 mA (Fig. 10). MPSA55/56 falls to about 0.4 (Fig. 11).
        let ratio = |m: Bjt| m.gain(1.0, 0.5) / m.gain(1.0, 0.01);
        assert!((0.24..0.32).contains(&ratio(SMALL_N)), "{}", ratio(SMALL_N));
        assert!((0.35..0.5).contains(&ratio(SMALL_P)), "{}", ratio(SMALL_P));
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
                let at = |be: f64, bc: f64| model.eval(be, bc, 2e5);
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

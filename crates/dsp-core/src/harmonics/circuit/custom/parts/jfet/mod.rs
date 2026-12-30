//! Mirrored drain-source and gate-source ports. Both depletion charges
//! use reverse voltage, so positive companion current leaves the gate.
use super::super::{model::Model, registry::ModelId};
use crate::harmonics::circuit::{
    mosfet::{DepletionCap, Fet, junction},
    solver::dk::{Integrator, StepCtx},
};
use audivane_protocol::circuit::CustomOverrides;

#[derive(Debug)]
pub(crate) struct Jfet {
    model: ModelId,
    fet: Fet,
    caps: [DepletionCap; 2],
}

impl Jfet {
    pub(crate) fn new(model: ModelId, o: CustomOverrides) -> Self {
        // onsemi MMBFJ113/D rev 5, 25 C, nominal -2 V family, figs 1,3,5.
        // Fig 10 suggests ~0.5%/V. Fig 11 at zero bias: Ciss ~16 pF,
        // Crss ~7 pF. Fit range: Vds 0..15 V, Vgs -1.4..0 V.
        // Generic devices use the stock follower's channel scale.
        let named = model == ModelId::J113V1;
        let vp = o.vp.unwrap_or(if named { 1.8 } else { 1.2 });
        let mut fet = Fet {
            k: 1.,
            vt: -vp,
            s: 2. * 1.3 * 0.02585,
            lambda: o.lambda.unwrap_or(0.005),
        };
        // Idss is the channel current measured at Vds=15 V.
        fet.k = o.idss.unwrap_or(if named { 0.016 } else { 0.0258 }) / fet.id(0., 15.).0;
        let caps = [o.cgs.unwrap_or(9e-12), o.cgd.unwrap_or(7e-12)].map(|c0| DepletionCap {
            c0,
            v0: 0.7,
            m: 0.5,
        });
        Self { model, fet, caps }
    }

    // (reverse charge, current, slope), GS then GD. Trial reads only.
    fn companions(&self, ctx: StepCtx, v: &[f64], s: &[f64]) -> [(f64, f64, f64); 2] {
        std::array::from_fn(|j| {
            let w = if j == 0 { -v[1] } else { v[0] - v[1] };
            let (q, c) = self.caps[j].q(w);
            let (a, b) = match ctx.integ {
                Integrator::Trapezoidal => (2. / ctx.h, s[2 * j + 1]),
                Integrator::BackwardEuler => (1. / ctx.h, 0.),
            };
            (q, a * (q - s[2 * j]) - b, a * c)
        })
    }
}

impl Model for Jfet {
    fn letter(&self) -> char {
        'j'
    }
    fn name(&self) -> &'static str {
        self.model.spec().token
    }
    fn terminals(&self) -> &'static [&'static str] {
        self.model.spec().terminals
    }
    fn ports(&self) -> &'static [(usize, usize)] {
        self.model.spec().ports
    }
    fn couplings(&self) -> &'static [(usize, usize)] {
        &[(0, 1), (1, 0)]
    }
    fn states(&self) -> usize {
        4
    }
    fn state_scale(&self, j: usize) -> f64 {
        if j.is_multiple_of(2) { 1e-11 } else { 1e-5 }
    }
    fn eval(
        &self,
        ctx: StepCtx,
        v: &[f64],
        s: &[f64],
        i: &mut [f64],
        jd: &mut [f64],
        jo: &mut [f64],
    ) {
        let (a, dg, dd) = self.fet.id(v[1], v[0]);
        let (g, gg) = junction(v[1], 35.);
        let (h, gh) = junction(v[1] - v[0], 35.);
        let [(_, cs, gs), (_, cd, gd)] = self.companions(ctx, v, s);
        i[0] = a - h + cd;
        i[1] = g + h - cs - cd;
        jd[0] = dd + gh + gd;
        jd[1] = gg + gh + gs + gd;
        jo[0] = dg - gh - gd;
        jo[1] = -gh - gd;
    }
    fn commit(&self, ctx: StepCtx, v: &[f64], _: &[f64], s: &mut [f64]) {
        let [(q, i, _), (r, j, _)] = self.companions(ctx, v, s);
        s[..4].copy_from_slice(&[q, i, r, j]);
    }
    fn rating(&self, v: &[f64], i: &[f64], _: &[f64]) -> Result<(), String> {
        if v[0].abs() > 35.
            || v[1].abs() > 35.
            || (v[1] - v[0]).abs() > 35.
            || v[0] * i[0] + v[1] * i[1] > 0.35
        {
            return Err("exceeds 35 V or 350 mW at rest".into());
        }
        Ok(())
    }
}

/// Inverting Pass H2-style example. Midpoint rheostat plus 33 ohms,
/// grounded source, peak volts, external line termination at out.
pub const H2: &str = include_str!("../../../../../../../protocol/catalog/circuits/jfet-line.txt");

#[cfg(test)]
mod tests;

//! `X plate rail out 0 se_4k8`: the single-ended output transformer of the
//! stock SE triode amp ([`SE_TRIODE_REFERENCE`]) as a custom part.
//!
//! The stock network, primary referred, is B+ to the gapped core (one
//! flux port) to `m`, the primary resistance from `m` to the plate, and
//! from `m` the leakage inductance, the secondary resistance and the
//! winding capacitance with the load across it, back to B+. Here the same
//! network has an isolated secondary in real volts:
//!
//! * elements: the primary resistance from `plate` to the internal node
//!   `m`, the secondary resistance from the internal node `xs` to `out`,
//!   and the winding capacitance, `n^2` times the primary-referred value,
//!   from `out` to ground;
//! * port 0, `rail` to `m`: the winding, its current the core's
//!   magnetising current ([`Core`] at the flux [`Flux`] integrates from
//!   the port voltage) less the leakage current;
//! * an auxiliary [`AUX_OHM`] element across port 0 whose current the port
//!   subtracts again. The circuit is unchanged; without it the plate and
//!   `m` would reach ground only through ports and the linear network's
//!   matrix would be singular (the stock netlist has the leakage
//!   inductance there, a linear element, which here lives in the port);
//! * port 1, `xs` to ground: the secondary, `-n` times the leakage
//!   current. The leakage flux integrates `-(v0 + n v1)`, the primary
//!   minus the referred secondary voltage, over the leakage inductance.
//!
//! The turns ratio `n` is signed so that `out` follows the plate end of
//! the primary (both inverting stages of the stock amp leave its output in
//! phase with its input). The load is the deck's external load at `out`,
//! fitted in secondary ohms ([`crate::harmonics::circuit::custom::TerminalLoad`]): the stock circuit
//! fits the same load referred by `n^2`.
//!
//! The core is frozen at the reference's DC calibration (its bias current
//! at the reference operating point), whatever the deck draws; the rating
//! rejects a rest flux beyond the protocol's 0.8 of saturation. The deck
//! may use one transformer, its `out` the `.out` speaker node with nothing
//! else on it, its secondary returned to ground (the registry's wiring
//! rules, [`crate::harmonics::circuit::custom::registry`]).

use crate::harmonics::circuit::custom::deck::{BuildError, Deck, DeckBuilder, OutputLevel};
use crate::harmonics::circuit::custom::model::Model;
use crate::harmonics::circuit::custom::parts::triode::TriodeModel;
use crate::harmonics::circuit::devices::{Core, Flux, koren};
use crate::harmonics::circuit::solver::dk::{Elem, StepCtx};
use audivane_protocol::circuit::{CircuitBias, SE_TRIODE_REFERENCE};

#[cfg(test)]
mod tests;

/// The transformer models a deck may name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransformerModel {
    /// `se_4k8`: the SE triode amp's 4 k to 8 ohm gapped transformer.
    Se4k8,
}

/// Highest rest flux over the saturation flux (the protocol's `dc_flux`
/// range).
pub const MAX_REST_FLUX: f64 = 0.8;

/// The auxiliary resistance across the primary winding, ohm (module
/// docs).
///
/// Why it exists: the leakage inductance lives in the coupled port, so
/// without a linear element from `m` the plate and `m` reach ground only
/// through ports and the linear network's matrix is singular. The element
/// gives them that path; port 0 subtracts its current again (`v0 / AUX`
/// in the current, `1 / AUX` in the slope), so the circuit is unchanged.
///
/// Safe range, 10 ohm to 1 k: across it the SET fixture's Newton counts
/// and overload stress counts are identical. The cancellation leaves a
/// rounding residual that grows with the value: at 10 k the admission
/// gate's offline residual check fails at rest. Below 10 ohm is untested.
pub const AUX_OHM: f64 = 100.0;
const AUX_G: f64 = 1.0 / AUX_OHM;

/// Local nodes.
const PLATE: usize = 0;
const RAIL: usize = 1;
const OUT: usize = 2;
const GROUND: usize = 3;
const M: usize = 4;
const XS: usize = 5;

/// State slots: the core's flux and last primary voltage, the leakage
/// flux and its last voltage.
const S_LAM: usize = 0;
const S_V0: usize = 1;
const S_PSI: usize = 2;
const S_W: usize = 3;

/// An output transformer ([module docs](self)).
#[derive(Clone, Copy, Debug)]
pub struct Transformer {
    pub model: TransformerModel,
    /// Turns ratio, primary over secondary.
    pub n: f64,
    /// Primary resistance, ohm.
    pub primary_ohm: f64,
    /// Secondary resistance, ohm (secondary side).
    pub secondary_ohm: f64,
    /// Winding capacitance on the secondary side, F.
    pub winding_f: f64,
    /// Leakage inductance, primary referred, H.
    pub leakage_h: f64,
    /// The reference bias current the core is calibrated at, A.
    pub reference_a: f64,
    pub core: Core,
}

impl Transformer {
    pub fn new(model: TransformerModel) -> Self {
        match model {
            TransformerModel::Se4k8 => {
                let c = &SE_TRIODE_REFERENCE;
                let t = &c.transformer;
                // The stock values (se_triode `Values::new` and `netlist`)
                // at the reference's fixed-bias operating point.
                debug_assert_eq!(c.bias, CircuitBias::Fixed);
                let reference_a = koren(c.power.tube).ip(c.power.bias_v, c.power.plate_v).0;
                let n2 = (t.plate_load_ohm - t.primary_ohm) / (t.nominal_ohm + t.secondary_ohm);
                Self {
                    model,
                    n: n2.sqrt(),
                    primary_ohm: t.primary_ohm.max(0.1),
                    secondary_ohm: (t.secondary_ohm * n2).max(0.1) / n2,
                    winding_f: t.winding_nf * 1e-9 * n2,
                    leakage_h: t.leakage_mh * 1e-3,
                    reference_a,
                    core: Core::gapped(t.primary_h, t.gap_share, t.dc_flux, reference_a),
                }
            }
        }
    }

    /// The square of the turns ratio.
    pub fn n2(&self) -> f64 {
        self.n * self.n
    }
}

impl Model for Transformer {
    fn letter(&self) -> char {
        'x'
    }
    fn name(&self) -> &'static str {
        match self.model {
            TransformerModel::Se4k8 => "se_4k8",
        }
    }
    fn terminals(&self) -> &'static [&'static str] {
        &["plate", "rail", "out", "ground"]
    }
    fn internal_nodes(&self) -> &'static [&'static str] {
        &["m", "xs"]
    }
    fn ports(&self) -> &'static [(usize, usize)] {
        &[(RAIL, M), (XS, GROUND)]
    }
    fn couplings(&self) -> &'static [(usize, usize)] {
        &[(0, 1), (1, 0)]
    }
    fn elements(&self) -> Vec<Elem> {
        vec![
            Elem::R(PLATE, M, self.primary_ohm),
            Elem::R(RAIL, M, AUX_OHM),
            Elem::R(XS, OUT, self.secondary_ohm),
            Elem::C(OUT, GROUND, self.winding_f),
        ]
    }
    fn dc_paths(&self) -> &'static [(usize, usize)] {
        &[(RAIL, M), (XS, GROUND)]
    }
    fn states(&self) -> usize {
        4
    }
    fn state_scale(&self, slot: usize) -> f64 {
        match slot {
            S_LAM => self.core.lambda_s,
            S_PSI => self.leakage_h * self.reference_a,
            _ => 1.0,
        }
    }
    #[inline]
    fn eval(
        &self,
        ctx: StepCtx,
        v: &[f64],
        s: &[f64],
        i: &mut [f64],
        jd: &mut [f64],
        jo: &mut [f64],
    ) {
        let (lam, k) = Flux {
            lam: s[S_LAM],
            v: s[S_V0],
        }
        .at(ctx, v[0]);
        let w = -(v[0] + self.n * v[1]);
        let psi = Flux {
            lam: s[S_PSI],
            v: s[S_W],
        }
        .at(ctx, w)
        .0;
        let (im, dim) = self.core.current(lam);
        let inv_l = self.leakage_h.recip();
        let il = psi * inv_l;
        let g = k * inv_l;
        i[0] = im - il - v[0] * AUX_G;
        i[1] = -self.n * il;
        jd[0] = dim * k + g - AUX_G;
        jd[1] = self.n * self.n * g;
        jo[0] = self.n * g;
        jo[1] = self.n * g;
    }
    #[inline]
    fn eval_currents(&self, ctx: StepCtx, v: &[f64], s: &[f64], i: &mut [f64]) {
        let lam = Flux {
            lam: s[S_LAM],
            v: s[S_V0],
        }
        .at(ctx, v[0])
        .0;
        let psi = Flux {
            lam: s[S_PSI],
            v: s[S_W],
        }
        .at(ctx, -(v[0] + self.n * v[1]))
        .0;
        let il = psi * self.leakage_h.recip();
        i[0] = self.core.current(lam).0 - il - v[0] * AUX_G;
        i[1] = -self.n * il;
    }
    #[inline]
    fn commit(&self, ctx: StepCtx, v: &[f64], _: &[f64], s: &mut [f64]) {
        let mut core = Flux {
            lam: s[S_LAM],
            v: s[S_V0],
        };
        core.commit(ctx, v[0]);
        let mut leak = Flux {
            lam: s[S_PSI],
            v: s[S_W],
        };
        leak.commit(ctx, -(v[0] + self.n * v[1]));
        (s[S_LAM], s[S_V0], s[S_PSI], s[S_W]) = (core.lam, core.v, leak.lam, leak.v);
    }
    fn rating(&self, v: &[f64], i: &[f64], s: &[f64]) -> Result<(), String> {
        let flux = s[S_LAM].abs() / self.core.lambda_s;
        if flux > MAX_REST_FLUX {
            return Err(format!(
                "saturates its core at rest: {:.0} mA DC, {:.0}% of saturation flux",
                (i[0] + v[0] * AUX_G).abs() * 1e3,
                flux * 100.0
            ));
        }
        Ok(())
    }
}

/// The stock SE triode amp ([`SE_TRIODE_REFERENCE`]) as a deck: a
/// medium-mu driver at 200 V, -6 V fixed bias, on a current source from
/// B+ (its set current less what its 10 Mohm output resistance supplies,
/// so the plate sits at 200 V); 0.47 uF into a 150 k leak to the -73 V
/// bias, a 1 k stopper, the low-mu power triode at 350 V into `se_4k8`,
/// regulated B+. Both grid stoppers and grid currents as stock. With
/// `reverse` the primary is wired the other way round (plate terminal on
/// B+): the output inverts.
pub fn set_amp(reverse: bool) -> Result<Deck, BuildError> {
    let v = SetValues::new();
    let mut d = DeckBuilder::new();
    d.set_input("in", 100e3, SET_INPUT_PEAK)?;
    d.set_output("out", OutputLevel::Speaker, SET_OUTPUT_PEAK)?;
    d.voltage("vb", "b", "0", v.bplus)?;
    d.voltage("vg", "gin", "in", v.driver_bias)?;
    d.voltage("vc", "bias", "0", v.power_bias)?;
    d.resistor("r1", "gin", "g1", 1e3)?;
    d.triode("t1", "p1", "g1", "0", TriodeModel::MediumMu)?;
    d.current("i1", "b", "p1", v.ccs_a)?;
    d.resistor("r2", "b", "p1", CCS_OUTPUT_OHM)?;
    d.capacitor("c1", "p1", "g2a", 0.47e-6)?;
    d.resistor("r3", "g2a", "bias", 150e3)?;
    d.resistor("r4", "g2a", "g2", 1e3)?;
    d.triode("t2", "p2", "g2", "0", TriodeModel::LowMuPower)?;
    let (plate, rail) = if reverse { ("b", "p2") } else { ("p2", "b") };
    d.transformer("x1", plate, rail, "out", "0", TransformerModel::Se4k8)?;
    d.finish()
}

/// The SET fixture's declared input peak, V (about 0 dBFS of the stock
/// drive at the driver grid).
pub const SET_INPUT_PEAK: f64 = 2.5;
/// The SET fixture's declared output peak, V.
pub const SET_OUTPUT_PEAK: f64 = 12.0;
/// The stock current source's output resistance, ohm.
pub const CCS_OUTPUT_OHM: f64 = 10e6;

/// The SET fixture's operating point, from the stock values.
#[derive(Clone, Copy, Debug)]
pub struct SetValues {
    pub bplus: f64,
    pub driver_bias: f64,
    pub power_bias: f64,
    /// The driver's quiescent current, A.
    pub driver_a: f64,
    /// The current source's setting, A.
    pub ccs_a: f64,
    /// The power triode's quiescent current, A.
    pub power_a: f64,
}

impl SetValues {
    pub fn new() -> Self {
        let c = &SE_TRIODE_REFERENCE;
        let power_a = koren(c.power.tube).ip(c.power.bias_v, c.power.plate_v).0;
        let driver_a = koren(c.driver.tube).ip(c.driver.bias_v, c.driver.plate_v).0;
        let bplus = c.power.plate_v + power_a * c.transformer.primary_ohm;
        Self {
            bplus,
            driver_bias: c.driver.bias_v,
            power_bias: c.power.bias_v,
            driver_a,
            ccs_a: driver_a - (bplus - c.driver.plate_v) / CCS_OUTPUT_OHM,
            power_a,
        }
    }
}

impl Default for SetValues {
    fn default() -> Self {
        Self::new()
    }
}

/// The stock SE triode amp driven and read in volts (offline reference).
#[cfg(any(test, feature = "custom-circuit-research"))]
pub mod reference {
    use crate::harmonics::circuit::se_triode::{Amp, ITER};
    use crate::harmonics::output_stage::Load;
    use audivane_protocol::circuit::SE_TRIODE_REFERENCE;

    /// The stock amp: driver grid volts (around its bias) in, secondary
    /// volts across the load out.
    #[derive(Clone, Debug)]
    pub struct StockSe {
        amp: Amp,
        in_scale: f64,
        out_volts: f64,
    }

    impl StockSe {
        pub fn new(load: &Load, rate: f64) -> Result<Self, String> {
            let amp = Amp::new(&SE_TRIODE_REFERENCE, load, rate)?;
            let (in_scale, out_volts) = amp.jack_calibration();
            Ok(Self {
                amp,
                in_scale,
                out_volts,
            })
        }

        pub fn bplus(&self) -> f64 {
            self.amp.vals.bplus
        }

        pub fn power_a(&self) -> f64 {
            self.amp.vals.iq_power
        }

        pub fn driver_a(&self) -> f64 {
            self.amp.vals.iq_driver
        }

        pub fn n2(&self) -> f64 {
            self.amp.vals.n2
        }

        /// One sample with the stock caps and retry; `None` if unsolved.
        pub fn tick(&mut self, volts: f64) -> Option<f64> {
            let (y, _) = self.amp.tick(volts / self.in_scale, 1, ITER, 3 * ITER);
            y.map(|y| y * self.out_volts)
        }
    }
}

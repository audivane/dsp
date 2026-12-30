//! `M drain gate source class_a_n|class_a_p`: the class A follower's
//! vertical power MOSFETs as custom parts.
//!
//! The two models are the stock follower's output pair, derived once from
//! [`MOSFET_FOLLOWER_REFERENCE`] with the push-pull topology (2 A, +-20 V,
//! 0.27 ohm, 0.1 ohm source resistors, the P device 0.5 dB stronger), and
//! evaluated with the stock laws of [`crate::harmonics::circuit::mosfet`]:
//!
//! * the EKV channel current with channel-length modulation ([`Fet::id`]);
//! * the body diode, a smooth knee at 0.6 V into 0.02 ohm, source to drain;
//! * the gate clamp, the stock bidirectional zener at the reference's 15 V
//!   into 5 ohm, gate to source;
//! * the linear gate-source capacitance (1.6 nF) and the depletion
//!   gate-drain charge ([`DepletionCap`]), both as charges discretised at
//!   the tick's own step and integrator, their charge and current history
//!   in the part's state.
//!
//! **Limiting.** After each Newton correction the channel voltage follows
//! SPICE's `DEVlimvds` and a step into the body diode or either knee of
//! the gate clamp stops one knee width past it ([`Model::limit`]). Without
//! it, 19 kHz overload above about +8 dB over the compression crossing
//! failed up to 40 % of ticks at 192 kHz; with it, no tick fails at 176.4
//! to 384 kHz up to 16 times the declared peak.
//!
//! **Polarity.** A P device is the N law in mirrored coordinates, as in the
//! stock amp: its ports are source to drain and source to gate, so the
//! same code gives both. Port 0 is the channel (`v_ds`, or `v_sd`), port 1
//! the gate (`v_gs`, or `v_sg`); the channel current depends on the gate
//! voltage and the gate-drain charge couples both ways.

use crate::harmonics::circuit::custom::model::Model;
use crate::harmonics::circuit::mosfet::{CGD, CGS, DepletionCap, Fet, diode, output_pair, zener};
use crate::harmonics::circuit::solver::dk::{Integrator, StepCtx};
use audivane_protocol::circuit::{
    FollowerTopology, MOSFET_FOLLOWER_REFERENCE, MosfetFollowerCircuit,
};
use std::sync::OnceLock;

/// The class A pair's reference: the stock follower in push-pull.
pub const PAIR_REFERENCE: MosfetFollowerCircuit = MosfetFollowerCircuit {
    topology: FollowerTopology::PushPull,
    ..MOSFET_FOLLOWER_REFERENCE
};

/// The gate clamp's voltage, V.
pub const GATE_CLAMP_V: f64 = PAIR_REFERENCE.gate_zener_v;
/// The body diode's knee (V) and on-resistance (ohm), as the stock amp's.
const BODY_KNEE: f64 = 0.6;
const BODY_OHM: f64 = 0.02;
/// The stock junction knee's width (`diode`'s softplus scale), V. A limited
/// step stops [`KNEE_STOP`] widths past a knee it crosses.
const KNEE_WIDTH: f64 = 0.03;
const KNEE_STOP: f64 = 1.0;

/// The channel voltage `vds` (own polarity) after a Newton correction:
/// SPICE's `DEVlimvds` above zero (growth to at most `3 vds + 2`, a fall
/// from saturation stopping at 2 V, small voltages kept within -0.5 to
/// 4 V), then the body diode's knee below. The gate voltage is not limited:
/// on the class A follower every threshold limit tried (SPICE's fetlim,
/// a stop or a logarithmic step at the threshold) cycled against Newton
/// and cost more ticks than it saved.
#[inline]
fn limvds(old: f64, new: f64) -> f64 {
    let new = if old >= 3.5 {
        if new > old {
            new.min(3.0 * old + 2.0)
        } else if new < 3.5 {
            new.max(2.0)
        } else {
            new
        }
    } else if old >= 0.0 {
        if new > old {
            new.min(4.0)
        } else {
            new.max(-0.5)
        }
    } else {
        new
    };
    hinge(old, new, -BODY_KNEE, -1.0)
}

/// A step that crosses the knee at `knee` into conduction (in direction
/// `dir`: +1 conducts above the knee, -1 below) stops [`KNEE_STOP`] widths
/// past it, where the law's slope is the on-resistance's.
#[inline]
fn hinge(old: f64, new: f64, knee: f64, dir: f64) -> f64 {
    let stop = knee + dir * KNEE_STOP * KNEE_WIDTH;
    if dir * (old - knee) < 0.0 && dir * (new - stop) > 0.0 {
        stop
    } else {
        new
    }
}

/// Rated dissipation at rest (W), drain-source voltage (V) and gate-source
/// voltage (V): a TO-247 vertical MOSFET's.
pub const MAX_WATTS: f64 = 125.0;
pub const MAX_VDS: f64 = 200.0;
pub const MAX_VGS: f64 = 20.0;

/// The `M` models.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MosfetModel {
    /// `class_a_n`: the follower's N device.
    ClassAN,
    /// `class_a_p`: the follower's P device (mirrored coordinates).
    ClassAP,
}

impl MosfetModel {
    pub fn name(self) -> &'static str {
        match self {
            Self::ClassAN => "class_a_n",
            Self::ClassAP => "class_a_p",
        }
    }

    /// The channel law, derived once from [`PAIR_REFERENCE`].
    pub fn fet(self) -> Fet {
        static PAIR: OnceLock<(Fet, Fet)> = OnceLock::new();
        let (n, p) = PAIR
            .get_or_init(|| output_pair(&PAIR_REFERENCE).expect("the reference pair is reachable"));
        match self {
            Self::ClassAN => *n,
            Self::ClassAP => *p,
        }
    }
}

// State slots: the gate-drain and gate-source charges and their currents
// at the last committed point.
const Q_GD: usize = 0;
const I_GD: usize = 1;
const Q_GS: usize = 2;
const I_GS: usize = 3;
const STATES: usize = 4;

/// `M drain gate source model` (module docs).
#[derive(Clone, Copy, Debug)]
pub struct Mosfet {
    pub model: MosfetModel,
    fet: Fet,
    cgd: DepletionCap,
    cgs: f64,
}

impl Mosfet {
    pub(crate) fn tuned(
        model: MosfetModel,
        o: audivane_protocol::circuit::CustomOverrides,
    ) -> Self {
        let mut f = model.fet();
        f.k = o.k.unwrap_or(f.k);
        f.vt = o.vt.unwrap_or(f.vt);
        f.lambda = o.lambda.unwrap_or(f.lambda);
        Self::with_law(model, f)
    }
    pub fn new(model: MosfetModel) -> Self {
        Self::with_law(model, model.fet())
    }

    /// `model`'s polarity with another channel law (tests: an N law in P
    /// coordinates is the exact mirror of the N part).
    pub fn with_law(model: MosfetModel, fet: Fet) -> Self {
        Self {
            model,
            fet,
            cgd: CGD,
            cgs: CGS,
        }
    }

    pub fn fet(&self) -> Fet {
        self.fet
    }

    /// Companion current and slope of charge `q` (capacitance `c`) from the
    /// committed charge `q0` and current `i0`.
    #[inline]
    fn charge(ctx: StepCtx, q: f64, c: f64, q0: f64, i0: f64) -> (f64, f64) {
        match ctx.integ {
            Integrator::Trapezoidal => (2.0 / ctx.h * (q - q0) - i0, 2.0 * c / ctx.h),
            Integrator::BackwardEuler => ((q - q0) / ctx.h, c / ctx.h),
        }
    }

    /// The gate-drain charge at the ports: `w = v_ds - v_gs = v_d - v_g`.
    #[inline]
    fn q_gd(&self, v: &[f64]) -> (f64, f64) {
        self.cgd.q(v[0] - v[1])
    }
}

impl Model for Mosfet {
    fn letter(&self) -> char {
        'm'
    }
    fn name(&self) -> &'static str {
        self.model.name()
    }
    fn terminals(&self) -> &'static [&'static str] {
        &["drain", "gate", "source"]
    }
    fn ports(&self) -> &'static [(usize, usize)] {
        match self.model {
            MosfetModel::ClassAN => &[(0, 2), (1, 2)],
            MosfetModel::ClassAP => &[(2, 0), (2, 1)],
        }
    }
    fn couplings(&self) -> &'static [(usize, usize)] {
        &[(0, 1), (1, 0)]
    }
    fn states(&self) -> usize {
        STATES
    }
    fn state_scale(&self, slot: usize) -> f64 {
        match slot {
            Q_GD | Q_GS => 1e-8,
            _ => 1e-3,
        }
    }

    #[inline]
    fn eval(
        &self,
        ctx: StepCtx,
        v: &[f64],
        state: &[f64],
        i: &mut [f64],
        jd: &mut [f64],
        jo: &mut [f64],
    ) {
        let (vds, vgs) = (v[0], v[1]);
        let (a, dg, dd) = self.fet.id(vgs, vds);
        let (b, db) = diode(-vds, BODY_KNEE, BODY_OHM);
        let (z, dz) = zener(vgs, GATE_CLAMP_V);
        let (q, c) = self.q_gd(v);
        let (cd, gd) = Self::charge(ctx, q, c, state[Q_GD], state[I_GD]);
        let (cs, gs) = Self::charge(ctx, self.cgs * vgs, self.cgs, state[Q_GS], state[I_GS]);
        // The gate-drain charge current flows drain to gate: into the
        // channel port and out of the gate port.
        i[0] = a - b + cd;
        i[1] = z - cd + cs;
        jd[0] = dd + db + gd;
        jd[1] = dz + gd + gs;
        jo[0] = dg - gd;
        jo[1] = -gd;
    }

    #[inline]
    fn eval_currents(&self, ctx: StepCtx, v: &[f64], state: &[f64], i: &mut [f64]) {
        let (vds, vgs) = (v[0], v[1]);
        let a = self.fet.id(vgs, vds).0;
        let b = diode(-vds, BODY_KNEE, BODY_OHM).0;
        let z = zener(vgs, GATE_CLAMP_V).0;
        let (q, c) = self.q_gd(v);
        let cd = Self::charge(ctx, q, c, state[Q_GD], state[I_GD]).0;
        let cs = Self::charge(ctx, self.cgs * vgs, self.cgs, state[Q_GS], state[I_GS]).0;
        i[0] = a - b + cd;
        i[1] = z - cd + cs;
    }

    #[inline]
    fn commit(&self, ctx: StepCtx, v: &[f64], _: &[f64], state: &mut [f64]) {
        let (q, c) = self.q_gd(v);
        let cd = Self::charge(ctx, q, c, state[Q_GD], state[I_GD]).0;
        let qs = self.cgs * v[1];
        let cs = Self::charge(ctx, qs, self.cgs, state[Q_GS], state[I_GS]).0;
        state[Q_GD] = q;
        state[I_GD] = cd;
        state[Q_GS] = qs;
        state[I_GS] = cs;
    }

    fn limits(&self) -> bool {
        true
    }
    /// Junction limiting: [`limvds`] on the channel, and a gate step into
    /// either knee of the clamp stops just past it.
    #[inline]
    fn limit(&self, old: &[f64], new: &mut [f64]) {
        new[0] = limvds(old[0], new[0]);
        let g = hinge(old[1], new[1], GATE_CLAMP_V, 1.0);
        new[1] = hinge(old[1], g, -GATE_CLAMP_V, -1.0);
    }

    fn rating(&self, v: &[f64], i: &[f64], _: &[f64]) -> Result<(), String> {
        let watts = v[0] * i[0];
        if watts > MAX_WATTS {
            return Err(format!(
                "dissipates {watts:.1} W at rest, above {MAX_WATTS} W"
            ));
        }
        if v[0].abs() > MAX_VDS {
            return Err(format!("has {:.0} V drain to source", v[0].abs()));
        }
        if v[1].abs() > MAX_VGS {
            return Err(format!(
                "has {:.1} V gate to source, beyond +-{MAX_VGS} V",
                v[1].abs()
            ));
        }
        Ok(())
    }
}

/// Reference decks around the pair (the parser is a later step). The
/// output is AC zero at rest in each: the gate admits them unchanged.
pub mod fixtures {
    use super::{MosfetModel, PAIR_REFERENCE};
    use crate::harmonics::circuit::custom::deck::{BuildError, Deck, DeckBuilder, OutputLevel};

    /// The push-pull follower's rest current per device, A, and rails, V.
    pub const PP_IQ: f64 = PAIR_REFERENCE.iq;
    pub const PP_RAIL: f64 = PAIR_REFERENCE.rail;
    /// Source resistors, gate stoppers, ohm.
    pub const PP_RS: f64 = PAIR_REFERENCE.source_resistor_ohm;
    pub const STOPPER: f64 = 220.0;

    /// Gate bias of `model` for `PP_IQ` with the output at 0 V: its
    /// `v_gs` at the channel's rest voltage plus the source resistor's
    /// drop.
    pub fn pp_bias(model: MosfetModel) -> f64 {
        let vds = PP_RAIL - PP_RS * PP_IQ;
        model.fet().vgs_for(PP_IQ, vds) + PP_RS * PP_IQ
    }

    /// The stock follower's push-pull output stage, driven at the gates by
    /// an ideal source: `class_a_n` from +20 V and `class_a_p` from -20 V,
    /// each gate through 220 ohm from its own bias source on the input (the
    /// spreader split so the output rests at 0 V), each source through
    /// 0.1 ohm to the output. 2 A standing current; the output into the
    /// speaker load. All device charges are the parts' own.
    pub fn push_pull() -> Result<Deck, BuildError> {
        let mut d = DeckBuilder::new();
        d.set_input("in", 10e3, 14.0)?;
        d.set_output("out", OutputLevel::Speaker, 14.0)?;
        d.voltage("vp", "vp", "0", PP_RAIL)?;
        d.voltage("vn", "vn", "0", -PP_RAIL)?;
        d.voltage("vbn", "bn", "in", pp_bias(MosfetModel::ClassAN))?;
        d.voltage("vbp", "in", "bp", pp_bias(MosfetModel::ClassAP))?;
        d.resistor("rgn", "bn", "gn", STOPPER)?;
        d.resistor("rgp", "bp", "gp", STOPPER)?;
        d.mosfet("m1", "vp", "gn", "sn", MosfetModel::ClassAN)?;
        d.mosfet("m2", "vn", "gp", "sp", MosfetModel::ClassAP)?;
        d.resistor("rsn", "sn", "out", PP_RS)?;
        d.resistor("rsp", "sp", "out", PP_RS)?;
        d.finish()
    }

    /// Common-source stage: drain resistor, source resistor, rail (V),
    /// output coupling (F).
    pub const CS_RD: f64 = 5.0;
    pub const CS_RS: f64 = 1.0;
    pub const CS_RAIL: f64 = 20.0;
    pub const CS_IQ: f64 = 2.0;
    pub const CS_COUPLING: f64 = 2200e-6;

    /// Gate bias of the common-source stage over the input, V (sign of the
    /// device's polarity).
    pub fn cs_bias(model: MosfetModel) -> f64 {
        let vds = CS_RAIL - CS_IQ * (CS_RD + CS_RS);
        model.fet().vgs_for(CS_IQ, vds) + CS_IQ * CS_RS
    }

    /// A single-ended common-source stage: 5 ohm drain resistor from the
    /// rail (+20 V for N, -20 V for P), 1 ohm unbypassed source resistor,
    /// 2 A at rest, the gate through 220 ohm from a bias source on the
    /// input, the drain into the speaker load through 2200 uF. The P stage
    /// is the N stage mirrored.
    pub fn common_source(model: MosfetModel) -> Result<Deck, BuildError> {
        let sign = match model {
            MosfetModel::ClassAN => 1.0,
            MosfetModel::ClassAP => -1.0,
        };
        let mut d = DeckBuilder::new();
        d.set_input("in", 10e3, 3.0)?;
        d.set_output("out", OutputLevel::Speaker, 6.0)?;
        d.voltage("vr", "vr", "0", sign * CS_RAIL)?;
        d.voltage("vb", "gb", "in", sign * cs_bias(model))?;
        d.resistor("rg", "gb", "g", STOPPER)?;
        d.resistor("rd", "vr", "d", CS_RD)?;
        d.resistor("rs", "s", "0", CS_RS)?;
        d.mosfet("m1", "d", "g", "s", model)?;
        d.capacitor("c1", "d", "out", CS_COUPLING)?;
        d.finish()
    }

    /// Reverse conduction: the input through 10 ohm into the output, an N
    /// and a P part from the output to ground with their gates held off by
    /// 1 k. Each body diode clamps one polarity (the N's below about
    /// -0.6 V, the P's above +0.6 V) while the gate-drain charges swing.
    pub fn body_clamp() -> Result<Deck, BuildError> {
        let mut d = DeckBuilder::new();
        d.set_input("in", 10e3, 1.0)?;
        d.set_output("out", OutputLevel::Speaker, 0.6)?;
        d.resistor("r1", "in", "out", 10.0)?;
        d.mosfet("m1", "out", "gn", "0", MosfetModel::ClassAN)?;
        d.resistor("rgn", "gn", "0", 1e3)?;
        d.mosfet("m2", "out", "gp", "0", MosfetModel::ClassAP)?;
        d.resistor("rgp", "gp", "0", 1e3)?;
        d.finish()
    }
}

#[cfg(test)]
mod tests;

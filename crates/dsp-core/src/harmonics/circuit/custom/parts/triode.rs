//! `T plate grid cathode model`: the stock Koren triode with grid current.

use crate::harmonics::circuit::custom::model::Model;
use crate::harmonics::circuit::devices::{Koren, koren};
use crate::harmonics::circuit::line_stage::FOLLOWER;
use crate::harmonics::circuit::solver::dk::StepCtx;
use audivane_protocol::circuit::TriodeType;

/// The triode archetypes: the three [`TriodeType`] values and the OTL's
/// mu-2 follower.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriodeModel {
    HighMu,
    MediumMu,
    LowMuPower,
    /// `otl_mu2`: the line stage's cathode follower tube.
    Follower,
}

impl TriodeModel {
    pub fn koren(self) -> Koren {
        match self {
            TriodeModel::HighMu => koren(TriodeType::HighMu),
            TriodeModel::MediumMu => koren(TriodeType::MediumMu),
            TriodeModel::LowMuPower => koren(TriodeType::LowMuPower),
            TriodeModel::Follower => FOLLOWER,
        }
    }

    /// Plate dissipation rating, W.
    fn max_dissipation(self) -> f64 {
        match self {
            TriodeModel::HighMu => 1.2,
            TriodeModel::MediumMu => 2.75,
            TriodeModel::LowMuPower => 40.0,
            TriodeModel::Follower => 13.0,
        }
    }
}

/// `T plate grid cathode model`: Koren plate current with grid current,
/// the stock law. Port 0 is grid to cathode, port 1 plate to cathode; the
/// plate current depends on the grid voltage (one coupling).
#[derive(Clone, Copy, Debug)]
pub struct Triode {
    pub model: TriodeModel,
    law: Koren,
}

impl Triode {
    pub fn new(model: TriodeModel) -> Self {
        Self {
            model,
            law: model.koren(),
        }
    }
}

impl Model for Triode {
    fn letter(&self) -> char {
        't'
    }
    fn name(&self) -> &'static str {
        match self.model {
            TriodeModel::HighMu => "high_mu",
            TriodeModel::MediumMu => "medium_mu",
            TriodeModel::LowMuPower => "low_mu_power",
            TriodeModel::Follower => "otl_mu2",
        }
    }
    fn terminals(&self) -> &'static [&'static str] {
        &["plate", "grid", "cathode"]
    }
    fn ports(&self) -> &'static [(usize, usize)] {
        &[(1, 2), (0, 2)]
    }
    fn couplings(&self) -> &'static [(usize, usize)] {
        &[(1, 0)]
    }
    #[inline]
    fn eval(
        &self,
        _: StepCtx,
        v: &[f64],
        _: &[f64],
        i: &mut [f64],
        jd: &mut [f64],
        jo: &mut [f64],
    ) {
        let (ig, dg) = self.law.ig(v[0]);
        let (ip, dvg, dvp) = self.law.ip(v[0], v[1]);
        i[0] = ig;
        i[1] = ip;
        jd[0] = dg;
        jd[1] = dvp;
        jo[0] = dvg;
    }
    #[inline]
    fn eval_currents(&self, _: StepCtx, v: &[f64], _: &[f64], i: &mut [f64]) {
        i[0] = self.law.ig(v[0]).0;
        i[1] = self.law.ip(v[0], v[1]).0;
    }
    fn rating(&self, v: &[f64], i: &[f64], _: &[f64]) -> Result<(), String> {
        let watts = v[1] * i[1];
        let max = self.model.max_dissipation();
        if watts > max {
            return Err(format!("dissipates {watts:.2} W at rest, above {max} W"));
        }
        if v[1] > 1000.0 {
            return Err(format!("has {:.0} V plate to cathode", v[1]));
        }
        Ok(())
    }
}

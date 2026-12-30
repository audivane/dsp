//! `D anode cathode silicon|tube`: the stock rectifier laws.

use crate::harmonics::circuit::custom::model::Model;
use crate::harmonics::circuit::devices::Rectifier;
use crate::harmonics::circuit::solver::dk::StepCtx;

/// The diode laws of [`Rectifier`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiodeLaw {
    Silicon,
    Tube,
}

impl DiodeLaw {
    fn rectifier(self) -> Rectifier {
        match self {
            DiodeLaw::Silicon => Rectifier::Silicon,
            DiodeLaw::Tube => Rectifier::Tube,
        }
    }
}

/// `D anode cathode silicon|tube`: one port, anode to cathode.
#[derive(Clone, Copy, Debug)]
pub struct Diode(pub DiodeLaw);

/// Most average forward current at rest, A.
const fn diode_max_current(law: DiodeLaw) -> f64 {
    match law {
        DiodeLaw::Silicon => 3.0,
        DiodeLaw::Tube => 0.25,
    }
}

impl Model for Diode {
    fn letter(&self) -> char {
        'd'
    }
    fn name(&self) -> &'static str {
        match self.0 {
            DiodeLaw::Silicon => "silicon",
            DiodeLaw::Tube => "tube",
        }
    }
    fn terminals(&self) -> &'static [&'static str] {
        &["anode", "cathode"]
    }
    fn ports(&self) -> &'static [(usize, usize)] {
        &[(0, 1)]
    }
    #[inline]
    fn eval(&self, _: StepCtx, v: &[f64], _: &[f64], i: &mut [f64], jd: &mut [f64], _: &mut [f64]) {
        (i[0], jd[0]) = self.0.rectifier().current(v[0]);
    }
    #[inline]
    fn eval_currents(&self, _: StepCtx, v: &[f64], _: &[f64], i: &mut [f64]) {
        i[0] = self.0.rectifier().current(v[0]).0;
    }
    fn rating(&self, v: &[f64], i: &[f64], _: &[f64]) -> Result<(), String> {
        let max = diode_max_current(self.0);
        if i[0] > max {
            return Err(format!("carries {:.3} A at rest, above {max} A", i[0]));
        }
        if v[0] < -1000.0 {
            return Err(format!("is reverse biased by {:.0} V", -v[0]));
        }
        Ok(())
    }
}

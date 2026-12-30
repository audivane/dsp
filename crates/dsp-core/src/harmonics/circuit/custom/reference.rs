//! Offline references: the tuned stock line stage in physical volts, for
//! comparing custom decks with the stock path (tests, and the
//! `custom-circuit-research` feature for the reference runner). Never part
//! of playback.

use crate::harmonics::circuit::line_stage::Amp;
use crate::harmonics::output_stage::Load;
use audivane_protocol::LoadRef;
use audivane_protocol::circuit::{
    CathodeFollower, LINE_STAGE_REFERENCE, LineLoad, LineStageCircuit, OTL_REFERENCE, TriodeType,
};

/// The catalog's `tube_otl_headphone` circuit.
pub fn otl_catalog() -> LineStageCircuit {
    LineStageCircuit {
        drive_v: 7.5,
        tube: TriodeType::HighMu,
        bplus_v: 200.0,
        plate_ohm: 100e3,
        cathode_ohm: 1500.0,
        bypass_uf: None,
        follower: Some(CathodeFollower {
            plate_v: 100.0,
            bias_v: -38.5,
            cathode_ohm: Some(3300.0),
        }),
        coupling_uf: 220.0,
        load: LineLoad::OutputStage,
        ..OTL_REFERENCE
    }
}

/// The catalog's `tube_output_stage` circuit into `load_ohm`.
pub fn tube_output_stage_catalog(load_ohm: f64) -> LineStageCircuit {
    LineStageCircuit {
        cathode_ohm: 1500.0,
        load: LineLoad::Resistor { ohm: load_ohm },
        ..LINE_STAGE_REFERENCE
    }
}

/// An archetype load by ID.
pub fn archetype(id: &str) -> Result<Load, String> {
    Load::from_ref(&LoadRef::Archetype { id: id.into() })
}

/// The stock line stage driven and read in volts: the first grid's source
/// voltage in, the voltage across the load out.
#[derive(Clone, Debug)]
pub struct StockLine {
    amp: Amp,
    in_scale: f64,
    out_volts: f64,
}

impl StockLine {
    /// The stock stage at `rate` (its own DC settle and calibration).
    pub fn new(c: &LineStageCircuit, load: &Load, rate: f64) -> Result<Self, String> {
        let amp = Amp::new(c, load, rate)?;
        let (in_scale, out_volts) = amp.jack_calibration();
        Ok(Self {
            amp,
            in_scale,
            out_volts,
        })
    }

    /// The main B+ the stock values derive, V.
    pub fn bplus(&self) -> f64 {
        self.amp.vals.bplus
    }

    /// One sample at `volts` with the stock per-attempt cap and retry;
    /// `None` on a sample no attempt solved.
    pub fn tick(&mut self, volts: f64) -> Option<f64> {
        use crate::harmonics::circuit::line_stage::ITER;
        let (y, _) = self.amp.tick(volts / self.in_scale, 1, ITER, 3 * ITER);
        y.map(|y| y * self.out_volts)
    }
}

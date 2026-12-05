//! Wire types for the offline Harmonics circuit fitter.

use super::*;
use crate::HarmonicsApproximation;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum HarmonicsFitPhase {
    Reference,
    Loading,
    Parameters,
    Residuals,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsFitResiduals {
    pub response_db: f64,
    pub h2_h5_db: f64,
    pub h2_h5_deg: f64,
    pub thd_db: f64,
    pub thd_trend_db: f64,
    pub harmonics_compared: usize,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum HarmonicsFitStatus {
    Running {
        phase: HarmonicsFitPhase,
    },
    Complete {
        approximation: Box<HarmonicsApproximation>,
        residuals: HarmonicsFitResiduals,
    },
    Failed {
        message: String,
    },
}

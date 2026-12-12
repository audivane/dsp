use super::super::*;
use crate::Stage;
use crate::harmonics::{Harmonics, HarmonicsAnalysisConfig, HarmonicsError};
use audivane_protocol::{HarmonicsLayer, HysteresisBassEq};

/// The harmonics config with `cfg` as its only layer.
pub(super) fn lone_config(cfg: &HysteresisConfig) -> HarmonicsAnalysisConfig {
    HarmonicsAnalysisConfig {
        enabled: true,
        layers: vec![HarmonicsLayer::Hysteresis(HysteresisLayer {
            enabled: cfg.enabled,
            preset: None,
            saturation: cfg.saturation,
            width: cfg.width,
            amount: cfg.amount,
            target_h3_db: cfg.target_h3_db,
            calibration_hz: cfg.calibration_hz,
            bass_eq: cfg.bass_eq.map(|(hz, db)| HysteresisBassEq {
                enabled: true,
                hz,
                db,
            }),
            asymmetry: (cfg.asymmetry != 0.0).then_some(cfg.asymmetry),
            machine: cfg.machine,
        })],
        ..Default::default()
    }
}

/// A lone tape layer in the harmonics stage, as the layer ships.
#[derive(Clone)]
pub(super) struct Lone {
    stage: Harmonics,
}

impl Lone {
    pub(super) fn try_new(
        cfg: &HysteresisConfig,
        rate: f64,
        channels: usize,
    ) -> Result<Self, HarmonicsError> {
        let stage = Harmonics::try_analysis(&lone_config(cfg), rate, channels)?;
        Ok(Self { stage })
    }

    pub(super) fn process(&mut self, chans: &mut [&mut [f64]]) {
        self.stage.process(chans);
    }

    pub(super) fn reset(&mut self) {
        self.stage.reset();
    }

    pub(super) fn core_state(&self, channel: usize) -> &ChannelState {
        self.stage.lone_hysteresis_state(channel)
    }

    pub(super) fn peak_gain_db(&self) -> f64 {
        self.stage.peak_gain_db()
    }

    pub(super) fn small_signal_gain_db(&self) -> f64 {
        self.stage.small_signal_gain_db()
    }

    pub(super) fn loudness_change_db(cfg: &HysteresisConfig) -> Result<f64, HarmonicsError> {
        Harmonics::analysis_loudness_change_db(&lone_config(cfg))
    }
}

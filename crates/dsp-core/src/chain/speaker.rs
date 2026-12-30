//! Monitoring and fault handling shared by live fits and offline physical models.

use super::{Chain, ChainError, ChainSpec};
use crate::Stage;
use crate::coupled_fit::{CoupledFit, Fault};
use crate::math::db::db_to_lin;
use crate::stereo::binaural::BinauralSet;

pub(super) trait Pressure: Stage {
    fn peak(&self) -> f64;
    fn has_destination(&self) -> bool;
    fn ir_tail_frames(&self) -> usize;
    fn fault(&self) -> Option<Fault>;
    fn valid_frames(&self) -> usize;
}

macro_rules! pressure {
    ($model:ty) => {
        impl Pressure for $model {
            fn peak(&self) -> f64 {
                self.peak
            }
            fn has_destination(&self) -> bool {
                self.has_destination()
            }
            fn ir_tail_frames(&self) -> usize {
                self.ir_tail_frames()
            }
            fn fault(&self) -> Option<Fault> {
                self.fault()
            }
            fn valid_frames(&self) -> usize {
                self.valid_frames
            }
        }
    };
}
pressure!(CoupledFit);

#[cfg(feature = "offline-physical-speaker")]
pressure!(crate::coupled_fit::physical::PhysicalSpeaker);

pub(super) struct Speaker {
    pub(super) model: Box<dyn Pressure>,
    pub(super) single_driver: bool,
    drive: f64,
    trim: f64,
}

impl Chain {
    /// Build with a prepared Speaker Lab export. All file access and filter
    /// planning must happen before the chain reaches the audio thread.
    pub fn try_new_with_speaker(
        spec: ChainSpec,
        binaural: Option<BinauralSet>,
        speaker: Option<CoupledFit>,
    ) -> Result<Self, ChainError> {
        Self::try_new_for_period(spec, binaural, speaker, None)
    }

    /// Build for a device callback, including every input chunk processed
    /// back-to-back in that callback. None uses the worker's portable default.
    pub fn try_new_for_period(
        spec: ChainSpec,
        binaural: Option<BinauralSet>,
        speaker: Option<CoupledFit>,
        input_period: Option<usize>,
    ) -> Result<Self, ChainError> {
        let stage = Speaker::prepare(&spec, binaural.as_ref(), speaker)?;
        Self::with_speaker_stage(spec, binaural, stage, input_period)
    }

    /// Only file renderers may construct the full nonlinear solver. No file
    /// reader or live config deserializer is involved in chain construction.
    #[cfg(feature = "offline-physical-speaker")]
    pub fn try_new_with_physical(
        spec: ChainSpec,
        binaural: Option<BinauralSet>,
        mut physical: Box<crate::coupled_fit::physical::PhysicalSpeaker>,
    ) -> Result<Self, ChainError> {
        if spec
            .config
            .speaker
            .as_ref()
            .is_some_and(|s| s.woofer_db != 0.0 || s.tweeter_db != 0.0)
        {
            return Err(ChainError::Speaker(
                "Driver gains require a fitted speaker profile".into(),
            ));
        }
        physical.reset();
        let stage = Speaker::from_model(&spec, binaural.as_ref(), physical, false)?;
        Self::with_speaker_stage(spec, binaural, Some(stage), None)
    }

    fn with_speaker_stage(
        spec: ChainSpec,
        binaural: Option<BinauralSet>,
        stage: Option<Speaker>,
        input_period: Option<usize>,
    ) -> Result<Self, ChainError> {
        Self::try_new_with_seed(
            spec,
            super::DEFAULT_SEED,
            binaural.as_ref(),
            stage,
            crate::upsampling::design::budget::RATIONAL_SWAP_PIPELINES,
            input_period,
        )
    }

    /// First fault in the live speaker stage since the last reset.
    pub fn speaker_fault(&self) -> Option<Fault> {
        self.pipeline.speaker.as_ref().and_then(|s| s.model.fault())
    }
}

impl Speaker {
    pub(super) fn prepare(
        spec: &ChainSpec,
        binaural: Option<&BinauralSet>,
        speaker: Option<CoupledFit>,
    ) -> Result<Option<Self>, ChainError> {
        let Some(mut fit) = speaker else {
            return Ok(None);
        };
        fit.validate_live().map_err(ChainError::Speaker)?;
        if let Some(cfg) = &spec.config.speaker {
            fit.set_driver_gains(cfg.woofer_db, cfg.tweeter_db)
                .map_err(ChainError::Speaker)?;
        }
        fit.reset();
        let single_driver = fit.single_driver();
        Self::from_model(spec, binaural, Box::new(fit), single_driver).map(Some)
    }

    fn from_model(
        spec: &ChainSpec,
        binaural: Option<&BinauralSet>,
        model: Box<dyn Pressure>,
        single_driver: bool,
    ) -> Result<Self, ChainError> {
        let config = &spec.config;
        let cfg = config
            .speaker
            .as_ref()
            .filter(|s| s.enabled)
            .ok_or_else(|| {
                ChainError::Speaker("loaded model requires an enabled speaker".into())
            })?;
        cfg.validate().map_err(ChainError::Speaker)?;
        if spec.sample_rate != 48_000 || spec.channels != 2 {
            return Err(ChainError::Speaker("requires 48 kHz stereo input".into()));
        }
        if binaural.is_some()
            || config
                .crossfeed
                .as_ref()
                .is_some_and(|c| c.wants_binaural())
        {
            return Err(ChainError::Speaker(
                "cannot combine with binaural crossfeed".into(),
            ));
        }
        if cfg.compensated != model.has_destination() {
            return Err(ChainError::Speaker(
                "destination does not match loaded model".into(),
            ));
        }
        if cfg.compensated
            && config
                .convolution
                .iter()
                .any(|c| c.enabled && c.calibration)
        {
            return Err(ChainError::Speaker(
                "room calibration already applied in speaker model".into(),
            ));
        }
        Ok(Self {
            drive: model.peak() * db_to_lin(cfg.drive_db),
            trim: db_to_lin(cfg.trim_db),
            single_driver,
            model,
        })
    }

    pub(super) fn process(&mut self, planar: &mut [Vec<f64>], frames: usize) {
        let [left, right] = planar else {
            unreachable!("speaker requires stereo");
        };
        let (left, right) = (&mut left[..frames], &mut right[..frames]);
        let peak = self.model.peak();
        for x in left.iter_mut().chain(&mut *right) {
            // Bound finite overshoots after pitch. Preserve NaN and infinity
            // for the raw stage's stereo fault latch.
            if x.is_finite() {
                *x = (*x * self.drive).clamp(-peak, peak);
            }
        }
        self.model.process(&mut [left, right]);
        for (l, r) in left.iter_mut().zip(right) {
            *l *= self.trim;
            *r *= self.trim;
            let max = l.abs().max(r.abs());
            if max > 1.0 {
                *l /= max;
                *r /= max;
            }
        }
    }
}

#[cfg(test)]
mod tests;

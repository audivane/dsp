//! Common plate envelope for fitted power channels on the same chassis.

use super::Harmonics;
use super::follow::SUB;
use crate::harmonics::layer::tube_dynamics::DynamicsState;
use audivane_protocol::HarmonicsSag;

#[derive(Clone, Debug)]
pub(super) struct FittedSupply {
    envelope: f64,
    attack: f64,
    release: f64,
    chassis_channels: usize,
    pos: usize,
}

impl FittedSupply {
    fn new(sag: HarmonicsSag, rate: f64, chassis_channels: usize) -> Self {
        let pole = |ms: f64| 1.0 - (-1000.0 / (ms * rate)).exp();
        Self {
            envelope: 0.0,
            attack: pole(sag.attack_ms),
            release: pole(sag.release_ms),
            chassis_channels,
            pos: 0,
        }
    }

    pub(super) fn reset(&mut self) {
        self.envelope = 0.0;
        self.pos = 0;
    }
}

impl Harmonics {
    pub(super) fn set_fitted_supply(
        &mut self,
        sag: HarmonicsSag,
        rate: f64,
        chassis_channels: usize,
    ) {
        if chassis_channels > 1 && sag.is_on() {
            self.attach_fitted_supply(sag, rate, chassis_channels);
        }
    }

    fn attach_fitted_supply(
        &mut self,
        sag: HarmonicsSag,
        rate: f64,
        chassis_channels: usize,
    ) -> bool {
        if self.fit_detector(0).is_some() {
            self.fitted_supply = Some(FittedSupply::new(sag, rate, chassis_channels));
            return true;
        }
        self.series
            .iter_mut()
            .any(|stage| stage.attach_fitted_supply(sag, rate, chassis_channels))
    }

    fn fit_detector(&mut self, channel: usize) -> Option<&mut DynamicsState> {
        self.groups
            .iter_mut()
            .find_map(|group| group.supply_state(channel).map(|(_, state)| state))
    }

    /// Read the fitted rail for a worker's burst measurement.
    pub(super) fn fitted_rail(&mut self) -> Option<f64> {
        self.groups
            .iter_mut()
            .find_map(|group| {
                group
                    .supply_state(0)
                    .map(|(core, state)| core.operating_point(state).0)
            })
            .or_else(|| self.series.iter_mut().find_map(Self::fitted_rail))
    }

    pub(super) fn process_fitted_supply(&mut self, channels: &mut [&mut [f64]]) {
        let mut supply = self.fitted_supply.take().expect("fitted chassis supply");
        let count = self.channels.min(channels.len());
        let channels = &mut channels[..count];
        let frames = channels.iter().map(|x| x.len()).max().unwrap_or(0);
        let mut start = 0;
        while start < frames {
            let until_flush = SUB - supply.pos;
            let n = self.prepare_series_follow(until_flush.min(frames - start));
            for i in 0..n {
                let mut draw = 0.0;
                for (ch, samples) in channels.iter_mut().enumerate() {
                    let Some(sample) = samples.get_mut(start + i) else {
                        continue;
                    };
                    let detector = self.fit_detector(ch).expect("built fitted supply detector");
                    detector.start_chassis_sample(supply.envelope);
                    self.process_series_sample(ch, sample, i);
                    let detector = self.fit_detector(ch).expect("built fitted supply detector");
                    draw += detector.chassis_demand();
                }
                let target = draw / supply.chassis_channels as f64;
                let coef = if target > supply.envelope {
                    supply.attack
                } else {
                    supply.release
                };
                supply.envelope += (target - supply.envelope) * coef;
            }
            if n == until_flush {
                for ch in 0..channels.len() {
                    self.end_block(ch);
                }
            }
            self.advance_series_follow(n);
            supply.pos = (supply.pos + n) % SUB;
            start += n;
        }
        self.fitted_supply = Some(supply);
    }
}

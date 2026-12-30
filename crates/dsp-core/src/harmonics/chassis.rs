//! Common plate envelope for fitted power channels on the same chassis.

mod wired;
mod worker;

use super::Harmonics;
use super::follow::SUB;
use crate::chain::workers::LanePool;
use crate::harmonics::circuit::FeedbackWork;
use crate::harmonics::layer::clip::CLEAN_RATE_HZ;
use crate::harmonics::layer::dispatch::LayerGroup;
use crate::harmonics::layer::tube_dynamics::DynamicsState;
use audivane_protocol::HarmonicsSag;
use std::sync::Arc;
use std::time::Instant;

/// Stage rates from this (×8 of 44.1 kHz, where a clip runs without its
/// own oversampling) up render a lone wired clip's chassis with its
/// detector found once per block ([`wired`]), its right channel on a
/// worker when the stage has one ([`worker`]).
const MIN_RATE: f64 = CLEAN_RATE_HZ;
/// The shortest callback that does, seconds. Shorter ones, and lower
/// rates, keep the general stereo loop.
const MIN_BLOCK_S: f64 = 0.010;

#[derive(Clone, Debug)]
pub(super) struct FittedSupply {
    envelope: f64,
    attack: f64,
    release: f64,
    chassis_channels: usize,
    pos: usize,
    rate: f64,
    worker: worker::Worker,
    /// Which loop ran the last block, and the general one forced (tests).
    #[cfg(test)]
    pub(super) ran: Ran,
    #[cfg(test)]
    pub(super) stereo_only: bool,
}

/// The loop that ran a block (tests).
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Ran {
    #[default]
    Nothing,
    Stereo,
    Wired,
    /// The right channel came back from the worker.
    Worker,
    /// The right channel replayed inline after its job went out.
    Replayed,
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
            rate,
            worker: worker::Worker::default(),
            #[cfg(test)]
            ran: Ran::Nothing,
            #[cfg(test)]
            stereo_only: false,
        }
    }

    pub(super) fn reset(&mut self) {
        self.envelope = 0.0;
        self.pos = 0;
    }

    /// The envelope after a frame whose channels drew `draw` in all.
    #[inline(always)]
    fn next_envelope(&self, envelope: f64, draw: f64) -> f64 {
        let target = draw / self.chassis_channels as f64;
        let coef = if target > envelope {
            self.attack
        } else {
            self.release
        };
        envelope + (target - envelope) * coef
    }

    /// What its worker made of the last callbacks.
    pub(super) fn take_work(&mut self) -> FeedbackWork {
        self.worker.take_outcome()
    }

    /// A stereo chassis callback of `frames` long enough at this rate for
    /// the wired render.
    fn long_stereo_block(&self, frames: usize) -> bool {
        self.chassis_channels == 2
            && self.rate >= MIN_RATE
            && frames as f64 >= MIN_BLOCK_S * self.rate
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

    /// Prepare the right channel's job for each wired chassis of this
    /// chain that a callback of up to `frames` can hand to worker 0 of
    /// `pool` (off the audio thread: it allocates).
    pub(crate) fn attach_fitted_supply_workers(&mut self, pool: &Arc<LanePool>, frames: usize) {
        if let Some(mut supply) = self.fitted_supply.take() {
            if supply.long_stereo_block(frames)
                && let Some(leaf) = self.wired_leaf()
            {
                supply.worker.attach(pool, &leaf, frames);
            }
            self.fitted_supply = Some(supply);
        }
        for stage in &mut self.series {
            stage.attach_fitted_supply_workers(pool, frames);
        }
    }

    /// Whether [`Self::attach_fitted_supply_workers`] would attach one.
    pub(crate) fn has_fitted_supply_worker_stage(&self, frames: usize) -> bool {
        self.fitted_supply
            .as_ref()
            .is_some_and(|supply| supply.long_stereo_block(frames) && self.is_wired_leaf())
            || self
                .series
                .iter()
                .any(|stage| stage.has_fitted_supply_worker_stage(frames))
    }

    /// Whether a fitted chassis of this chain has its worker attached.
    pub(crate) fn has_fitted_supply_worker(&self) -> bool {
        self.fitted_supply
            .as_ref()
            .is_some_and(|supply| supply.worker.is_attached())
            || self.series.iter().any(Self::has_fitted_supply_worker)
    }

    /// Render every fitted chassis inline from now on (off the audio
    /// thread: it frees the jobs).
    pub(crate) fn detach_fitted_supply_workers(&mut self) {
        if let Some(supply) = &mut self.fitted_supply {
            supply.worker = worker::Worker::default();
        }
        for stage in &mut self.series {
            stage.detach_fitted_supply_workers();
        }
    }

    /// The chain started this callback at `at`: a fitted chassis's wait
    /// for its worker leaves room for the rest of the callback.
    pub(crate) fn start_fitted_supply_callback(&mut self, at: Instant) {
        if let Some(supply) = &mut self.fitted_supply {
            supply.worker.start_callback(at);
        }
        for stage in &mut self.series {
            stage.start_fitted_supply_callback(at);
        }
    }

    /// Whether this stage has the shape [`Self::wired_leaf`] takes.
    fn is_wired_leaf(&self) -> bool {
        self.wired_stage()
            && matches!(self.groups.as_slice(), [LayerGroup::Clip(group)] if group.is_wired_stereo())
    }

    /// One callback of the chassis. `allow_worker`: the stage's internal
    /// workers may run now.
    pub(super) fn process_fitted_supply(
        &mut self,
        channels: &mut [&mut [f64]],
        allow_worker: bool,
    ) {
        let mut supply = self.fitted_supply.take().expect("fitted chassis supply");
        let callback_start = supply.worker.take_callback_start();
        if !self.process_wired_supply(&mut supply, channels, allow_worker, callback_start) {
            #[cfg(test)]
            {
                supply.ran = Ran::Stereo;
            }
            self.process_stereo_supply(&mut supply, channels);
        }
        self.fitted_supply = Some(supply);
    }

    /// A long stereo callback of a lone wired clip, without per-sample
    /// lookups ([`wired`]), its right channel on the worker if admitted
    /// ([`worker`]). `false`: not this shape, nothing ran.
    fn process_wired_supply(
        &mut self,
        supply: &mut FittedSupply,
        channels: &mut [&mut [f64]],
        allow_worker: bool,
        callback_start: Option<Instant>,
    ) -> bool {
        #[cfg(test)]
        if supply.stereo_only {
            return false;
        }
        let [left, right] = channels else {
            return false;
        };
        if left.len() != right.len() || !supply.long_stereo_block(left.len()) {
            return false;
        }
        let Some(leaf) = self.wired_leaf() else {
            return false;
        };
        if allow_worker
            && supply.worker.is_attached()
            && supply.run_split(leaf, [&mut **left, &mut **right], callback_start)
        {
            return true;
        }
        let leaf = self.wired_leaf().expect("the same wired stage");
        #[cfg(test)]
        {
            supply.ran = Ran::Wired;
        }
        supply.run_wired(leaf, [&mut **left, &mut **right]);
        true
    }

    /// Every channel one frame at a time: each channel's frame on the
    /// envelope, then the envelope on their summed draw.
    fn process_stereo_supply(&mut self, supply: &mut FittedSupply, channels: &mut [&mut [f64]]) {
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
                supply.envelope = supply.next_envelope(supply.envelope, draw);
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
    }
}

#[cfg(test)]
mod tests;

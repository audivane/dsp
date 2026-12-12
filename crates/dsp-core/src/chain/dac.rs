//! A plain chain's virtual DAC (its end, without a Harmonics Source point):
//! the music's need learnt on the chain's output before the volume, into
//! the output's store, and the cut given back by the digital volume
//! ([`crate::output::dac_headroom`]).

use crate::level::gain::StereoGainRamp;
use crate::math::db::{db_to_lin, lin_to_db};
use crate::output::dac_headroom::{DacHeadroom, NeedRamp, SwitchFall, cut_db};
use crate::output::limiter::PeakNeed;
use audivane_protocol::{LimiterConfig, LimiterMode};

/// Below this gain (-120 dB) a channel counts as muted.
const MIN_GAIN: f64 = 1e-6;

/// A gain slot's level in dB for the cut: at most 0 (a boost counts as
/// unity), `-inf` when muted or not finite.
#[inline]
pub(super) fn gain_db(g: f64) -> f64 {
    if !g.is_finite() || g <= MIN_GAIN {
        f64::NEG_INFINITY
    } else {
        lin_to_db(g.min(1.0))
    }
}

/// The plain virtual DAC of a chain: with `auto_headroom` it learns and
/// applies the need; in every mode it plays a switch's fall
/// ([`SwitchFall`]), so turning A/B off onto a chain that cuts less never
/// steps up.
pub(super) struct PlainDac {
    auto: bool,
    detector: PeakNeed,
    need: NeedRamp,
    events: u64,
    /// The cut applied on the last frame, dB.
    pub(super) db: f64,
}

impl PlainDac {
    pub(super) fn new(limiter: &LimiterConfig, output_rate: u32, channels: usize) -> Self {
        Self {
            auto: limiter.mode == LimiterMode::AutoHeadroom,
            detector: PeakNeed::for_limiter(limiter, output_rate, channels),
            need: NeedRamp::new(
                channels,
                crate::level::gain::ramp_frames_for_rate(output_rate),
            ),
            events: 0,
            db: 0.0,
        }
    }

    /// It learns and applies the need (`auto_headroom`).
    pub(super) fn auto(&self) -> bool {
        self.auto
    }

    /// Learn from `frames` of `chans` (the chain's output before the
    /// volume) when `learning`, then play the volume `gain` and the cut on
    /// them, frame by frame while either moves, so the cut follows the
    /// volume exactly (a volume step down never lifts a sample).
    /// Allocation-free.
    pub(super) fn process(
        &mut self,
        store: &DacHeadroom,
        fall: &mut SwitchFall,
        chans: &mut [Vec<f64>],
        frames: usize,
        gain: &mut StereoGainRamp,
        learning: bool,
    ) {
        if !self.auto {
            // No need of its own: only a switch's fall, then the volume.
            fall.start_block(store, 0.0, learning);
            if !fall.active() {
                self.db = 0.0;
                gain.process_planar(chans, frames);
            } else {
                for i in 0..frames {
                    let g = gain.next_frame();
                    fall.advance();
                    self.db = fall.excess_db();
                    let cut = db_to_lin(-self.db);
                    for (c, chan) in chans.iter_mut().enumerate() {
                        chan[i] *= g[c.min(2)] * cut;
                    }
                }
            }
            if learning {
                store.set_heard_db(self.db);
            }
            return;
        }
        self.detector.sync(store);
        self.need.sync(store);
        let now = gain.current().map(gain_db);
        let before = cut_db(self.need.applied(), |c| now[c.min(2)]);
        if learning {
            let mut rose = false;
            for i in 0..frames {
                rose |= self.detector.push(chans, i, 1.0);
            }
            if rose && self.detector.publish(store) {
                self.need.sync(store);
                let after = cut_db(self.detector.need_db(), |c| now[c.min(2)]);
                if after > before {
                    self.events += 1;
                }
            }
        }
        fall.start_block(store, before, learning);
        if !(gain.is_ramping() || self.need.moving() || fall.active()) {
            let g = gain.current();
            self.db = cut_db(self.need.applied(), |c| gain_db(g[c.min(2)])) + fall.excess_db();
            let cut = db_to_lin(-self.db);
            for (c, chan) in chans.iter_mut().enumerate() {
                let k = g[c.min(2)] * cut;
                if k != 1.0 {
                    for x in &mut chan[..frames] {
                        *x *= k;
                    }
                }
            }
        } else {
            for i in 0..frames {
                let g = gain.next_frame();
                self.need.advance();
                fall.advance();
                self.db = cut_db(self.need.applied(), |c| gain_db(g[c.min(2)])) + fall.excess_db();
                let cut = db_to_lin(-self.db);
                for (c, chan) in chans.iter_mut().enumerate() {
                    chan[i] *= g[c.min(2)] * cut;
                }
            }
        }
        if learning {
            store.set_heard_db(self.db);
        }
    }

    /// Steps that pulled the level down since the last call.
    pub(super) fn take_events(&mut self) -> u64 {
        std::mem::take(&mut self.events)
    }
}

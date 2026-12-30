//! The channels' stages after crossfeed, one lane per worker thread.

use super::overlap::WorkTiming;
use super::upstream::{FadeAt, mix_fade};
use crate::Stage;
use crate::chain::workers::{Lane, LanePool, LaneWork};
use crate::convolution::conv::Convolver;
use crate::eq::biquad::Eq;
use crate::harmonics::Harmonics;
use crate::harmonics::circuit::FeedbackWork;
use crate::harmonics::process::{CircuitTiming, InputHighPassSnapshot};
use crate::upsampling::presets::UpsamplerRuntime;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// One channel's stages after crossfeed: EQ → convolution → upsampler →
/// harmonics, each a single-channel part of the
/// pipeline's own stage ([`super::pipeline::Pipeline::split`]), with the channel's buffers.
pub(super) struct ChannelTail {
    pub(super) eq: Option<Eq>,
    /// The outgoing EQ of an upstream edit's fade, its input
    /// (`input`'s length; empty without a convolution) and this block's
    /// place in the fade (see [`super::upstream::Outgoing`]).
    pub(super) out_eq: Option<Eq>,
    pub(super) out_input: Vec<f64>,
    pub(super) fade: Option<FadeAt>,
    pub(super) conv: Option<Convolver>,
    pub(super) up: Option<Box<dyn UpsamplerRuntime>>,
    pub(super) timed: bool,
    pub(super) up_time: Duration,
    pub(super) harm: HarmonicTail,
    /// The channel at the input rate, copied in after crossfeed.
    pub(super) input: Vec<f64>,
    /// The upsampler's output (empty without one).
    pub(super) output: Vec<f64>,
}

impl ChannelTail {
    /// The same operations, in the same order, as [`super::pipeline::Pipeline::finish`]
    /// runs on this channel without workers.
    fn process(&mut self, frames: usize, out_frames: usize) {
        let Self {
            eq,
            out_eq,
            out_input,
            fade,
            conv,
            up,
            timed,
            up_time,
            harm,
            input,
            output,
        } = self;
        let x = &mut input[..frames];
        if let Some(eq) = eq {
            eq.process(&mut [&mut *x]);
        }
        if let Some(at) = *fade {
            let o = &mut out_input[..frames];
            if let Some(eq) = out_eq {
                eq.process(&mut [&mut *o]);
            }
            mix_fade(x, o, at);
        }
        if let Some(conv) = conv {
            conv.process(&mut [&mut *x]);
        }
        let out: &mut [f64] = if let Some(up) = up {
            let y = &mut output[..out_frames];
            let start = timed.then(Instant::now);
            up.process(&[&*x], &mut [&mut *y]);
            if let Some(start) = start {
                *up_time = start.elapsed();
            }
            y
        } else {
            x
        };
        harm.process(out, *timed, 0);
    }

    pub(super) fn result(&self, out_frames: usize) -> &[f64] {
        if self.up.is_some() {
            &self.output[..out_frames]
        } else {
            &self.input[..out_frames]
        }
    }

    pub(super) fn reset_to(&mut self, pos: u64, clear_conv: bool) {
        if let Some(eq) = &mut self.eq {
            eq.reset();
        }
        if let Some(conv) = &mut self.conv.as_mut().filter(|_| clear_conv) {
            conv.reset();
        }
        if let Some(up) = &mut self.up {
            up.reset_to(pos);
        }
        if let Some(harm) = &mut self.harm.harmonics {
            harm.reset();
        }
    }
}

/// Harmonics for one channel, with its share of the live tap.
pub(super) struct HarmonicTail {
    pub(super) harmonics: Option<Harmonics>,
    pub(super) circuit_time: CircuitTiming,
    pub(super) tap: bool,
    pub(super) tap_in: Vec<f32>,
    pub(super) tap_out: Vec<f32>,
    pub(super) tap_scale: f64,
}

impl HarmonicTail {
    /// A delayed path passes through its startup padding without advancing
    /// the circuit. Tap padding represents silence on the same output grid.
    pub(super) fn process(&mut self, out: &mut [f64], timed: bool, padding: usize) {
        if let Some(harm) = &mut self.harmonics {
            let tap = self.tap && self.tap_in.len() >= out.len() && self.tap_out.len() >= out.len();
            if tap {
                for (t, &v) in self.tap_in.iter_mut().zip(out.iter()) {
                    *t = (v * self.tap_scale) as f32;
                }
            }
            self.circuit_time = if padding < out.len() {
                harm.process_layers_timed(&mut [&mut out[padding..]], timed)
            } else {
                CircuitTiming::default()
            };
            if padding < out.len() {
                harm.process_output(&mut [&mut out[padding..]]);
            }
            if tap {
                for (t, &v) in self.tap_out.iter_mut().zip(out.iter()) {
                    *t = (v * self.tap_scale) as f32;
                }
            }
        }
    }
}

/// The channels one thread runs in a block.
pub(super) struct TailLane {
    pub(super) tails: Vec<ChannelTail>,
    pub(super) frames: usize,
    pub(super) out_frames: usize,
    pub(super) time_completion: bool,
    pub(super) timing: Option<WorkTiming>,
}

impl LaneWork for TailLane {
    fn run(&mut self) {
        let start = self.time_completion.then(Instant::now);
        for tail in &mut self.tails {
            tail.process(self.frames, self.out_frames);
        }
        self.timing = start.map(|start| WorkTiming {
            start,
            end: Instant::now(),
            stage: self.tails.iter().map(|t| t.up_time).sum(),
            class_ab: Duration::ZERO,
        });
    }
}

pub(super) struct FollowerRender {
    pub(super) assigned: Arc<std::sync::atomic::AtomicBool>,
    pub(super) deadline: Option<Instant>,
    pub(super) timed_out: bool,
    /// An incomplete block since the caller set its worker window.
    pub(super) incomplete: bool,
}

impl FollowerRender {
    pub(super) fn stop_dispatching(&mut self) {
        self.timed_out = true;
        self.deadline = None;
    }
}

/// A pipeline's stages after crossfeed, one lane per thread: lane 0 on the
/// audio thread, lane `k` on worker `k - 1`.
pub(super) struct SplitTail {
    pub(super) pool: Arc<LanePool>,
    pub(super) overlap: Option<super::overlap::StageOverlap>,
    pub(super) follower: Option<FollowerRender>,
    /// Consecutive channel groups, in channel order.
    pub(super) lanes: Vec<Lane<TailLane>>,
    /// The lanes have no stages: the split exists only for the joint
    /// Harmonics stage's chassis worker, and they run on this thread.
    pub(super) bare: bool,
    /// Per-channel history held by the callback even while a lane is out.
    pub(super) input_hp: Vec<InputHighPassSnapshot>,
    /// Lanes handed to a worker in this block, as a bit mask.
    pub(super) submitted: u64,
    /// Until when [`super::pipeline::Pipeline::finish`] waits for them.
    pub(super) deadline: Instant,
    /// A lane missed its deadline (or was still out at a reset): the
    /// pipeline is silent until every lane is back, then reset.
    pub(super) stalled: bool,
    /// Start of this playback block, for an inline fallback's real budget.
    pub(super) period_start: Instant,
    pub(super) feedback_work: FeedbackWork,
    /// Playback blocks with a worker deadline miss or an over-budget fallback.
    pub(super) late: u64,
}

impl SplitTail {
    /// During a timeout the callback still owns the pre-dispatch input
    /// high-passes. Refuse even those if another job came back poisoned.
    pub(super) fn can_use_input_hp_snapshot(&self) -> bool {
        self.stalled
            && !self.all_idle()
            && !self.lanes.iter().any(|l| l.is_idle() && l.is_poisoned())
            && !self
                .overlap
                .iter()
                .flat_map(|o| o.jobs.iter().flatten())
                .any(|l| l.is_idle() && l.is_poisoned())
    }

    /// No lane holds an EQ or a room convolver (they stay whole in the
    /// pipeline, as with a filter matrix or a bare split): the filters
    /// before the lanes hand over as from an unsplit pipeline.
    pub(super) fn input_filters_whole(&mut self) -> bool {
        !self.stalled
            && self.lanes.iter_mut().all(|lane| {
                lane.get_mut().is_some_and(|work| {
                    work.tails
                        .iter()
                        .all(|tail| tail.eq.is_none() && tail.conv.is_none())
                })
            })
    }

    pub(super) fn note_late(&mut self) {
        self.pool.note_late();
        self.late += 1;
    }

    /// Count an overrun with valid samples once and latch inline dispatch.
    pub(super) fn note_follower_overrun(&mut self) {
        if self.submitted != 0
            && let Some(follower) = &mut self.follower
            && follower
                .deadline
                .is_some_and(|limit| Instant::now() >= limit)
        {
            follower.stop_dispatching();
            self.note_late();
        }
    }

    pub(super) fn note_silence(&mut self) {
        if let Some(follower) = &mut self.follower {
            follower.incomplete = true;
        }
        self.note_late();
    }

    /// Every lane is back from its worker.
    pub(super) fn all_idle(&self) -> bool {
        self.lanes.iter().all(Lane::is_idle) && self.overlap.as_ref().is_none_or(|o| o.all_idle())
    }

    pub(super) fn poisoned(&self) -> bool {
        self.lanes.iter().any(Lane::is_poisoned)
            || self.overlap.as_ref().is_some_and(|o| o.poisoned())
    }
}

//! A keeps the audio thread and its normal right worker. B finishes on
//! auxiliary worker 1, leaving auxiliary worker 0 for its right channel.
//! Both starts (including Source publication) stay on the audio thread.

use super::super::pipeline::Readiness;
use super::{AbChain, ChainConfig, LanePool, Pipeline, RateRatio};
use crate::chain::workers::{Lane, LaneWork};
use std::mem::swap;
use std::sync::Arc;
use std::time::Instant;

const COORDINATOR: usize = 1;

pub(super) struct Parallel {
    pool: Arc<LanePool>,
    lane: Lane<Finish>,
    pending: bool,
    late: u64,
    prior_late: u64,
}

struct Finish {
    // A neutral shell for Pipeline::finish. Only the split tail, its
    // buffers and its joint stage travel. Upstream state, controls, the
    // frame grid and shared headroom remain accessible even during a stall.
    tail: Pipeline,
    frames: usize,
    out_frames: usize,
    valid: bool,
}

impl Finish {
    fn exchange(&mut self, b: &mut Pipeline) {
        swap(&mut self.tail.split, &mut b.split);
        swap(&mut self.tail.harmonics, &mut b.harmonics);
        swap(&mut self.tail.harm_tap, &mut b.harm_tap);
        swap(&mut self.tail.planar, &mut b.planar);
        swap(&mut self.tail.upsampled, &mut b.upsampled);
        swap(&mut self.tail.stage_timing, &mut b.stage_timing);
    }
}

impl LaneWork for Finish {
    fn run(&mut self) {
        self.valid = self.tail.finish_nested(self.frames, self.out_frames);
    }
}

impl AbChain {
    /// Attach at construction instead of attach_workers. Returns whether
    /// either side attached, including the ordinary two-thread fallback.
    pub fn attach_parallel_workers(&mut self, main: &Arc<LanePool>, aux: &Arc<LanePool>) -> bool {
        let eligible = |p: &Pipeline| {
            p.split.is_none()
                && p.circuit_counts.is_some()
                && p.harmonics
                    .as_ref()
                    .is_some_and(|h| !h.shares_channel_state() || h.has_circuit_worker())
        };
        if self.channels != 2
            || Arc::ptr_eq(main, aux)
            || aux.workers() < 2
            || !eligible(&self.a)
            || !eligible(&self.b)
        {
            return self.attach_workers(main);
        }
        let Ok(tail) = Pipeline::new(
            &ChainConfig::neutral(),
            self.sample_rate,
            2,
            1,
            None,
            RateRatio::ONE,
            None,
            None,
            1,
            Default::default(),
        ) else {
            return self.attach_workers(main);
        };
        if !self.a.split(main, true, false) {
            return self.b.split(main, true, false);
        }
        if self.b.split(aux, true, false) {
            self.parallel = Some(Parallel {
                pool: Arc::clone(aux),
                lane: Lane::new(Finish {
                    tail,
                    frames: 0,
                    out_frames: 0,
                    valid: false,
                }),
                pending: false,
                late: 0,
                prior_late: 0,
            });
        }
        true
    }
}

impl Parallel {
    pub(super) fn pending(&self) -> bool {
        self.pending
    }

    pub(super) fn late(&self) -> u64 {
        self.late + if self.pending { self.prior_late } else { 0 }
    }

    pub(super) fn available(&self) -> bool {
        self.pool.is_idle(COORDINATOR) && self.pool.is_idle(0)
    }

    pub(super) fn dispatch(
        &mut self,
        b: &mut Pipeline,
        frames: usize,
        out_frames: usize,
    ) -> Option<Instant> {
        let deadline = b.split.as_ref()?.deadline;
        let job = self.lane.get_mut()?;
        job.frames = frames;
        job.out_frames = out_frames;
        job.tail.ratio = b.ratio;
        job.tail.pos = b.pos;
        job.tail.stage_volume = b.stage_volume;
        job.tail.match_trim = b.match_trim;
        self.prior_late = b.late_blocks();
        job.exchange(b);
        if self.pool.submit(COORDINATOR, &mut self.lane) {
            self.pending = true;
            Some(deadline)
        } else {
            self.lane.get_mut().unwrap().exchange(b);
            None
        }
    }

    pub(super) fn join(&mut self, b: &mut Pipeline, deadline: Instant) -> bool {
        if !self.pool.wait(COORDINATOR, &self.lane, deadline) {
            self.pool.note_late();
            self.late += 1;
            return false;
        }
        if self.lane.is_poisoned() {
            return false;
        }
        let job = self.lane.get_mut().unwrap();
        job.exchange(b);
        self.pending = false;
        if !job.valid
            && let Some(split) = b.split.as_mut().filter(|s| s.stalled)
        {
            split.note_silence();
        }
        job.valid
    }

    pub(super) fn recover(&mut self, b: &mut Pipeline) -> Readiness {
        if !self.pending {
            return b.ready();
        }
        if !self.lane.is_idle() || self.lane.is_poisoned() {
            return Readiness::Silent;
        }
        let job = self.lane.get_mut().unwrap();
        // A nested right job may itself have missed its deadline. Wait
        // for both handbacks before a single reset at the current grid.
        if job.tail.ready() == Readiness::Silent {
            return Readiness::Silent;
        }
        job.exchange(b);
        self.pending = false;
        b.conv_clean = false;
        // Keep recovery latched across empty callbacks and a still-late A.
        b.split.as_mut().unwrap().stalled = true;
        Readiness::Recovered
    }
}

#[cfg(test)]
mod tests;

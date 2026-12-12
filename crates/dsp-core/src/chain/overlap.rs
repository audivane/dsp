//! Fixed-delay overlap between the stereo upsampler and Harmonics. The
//! rings hold exactly one configured span on the output frame grid. A
//! callback takes its frames from the rings before replacing those slots
//! with newly upsampled frames. This works for short callbacks and ratios
//! whose output length changes from call to call.

use super::tail::HarmonicTail;
use super::tap::touched_vec;
use crate::Stage;
use crate::chain::workers::{Lane, LanePool, LaneWork};
use crate::harmonics::process::InputHighPassSnapshot;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A completed timed job's attributable DSP time and scheduling interval.
#[derive(Clone, Copy)]
pub(super) struct WorkTiming {
    pub(super) start: Instant,
    pub(super) end: Instant,
    pub(super) stage: Duration,
    pub(super) class_ab: Duration,
}

/// The longest stereo lane's stage time, plus dispatch and any exposed
/// hand-back delay. Other DSP inside a job (for example room convolution
/// before the upsampler) stays out of the stage's counter.
pub(super) fn stage_wall(
    fork: Instant,
    jobs: [Option<WorkTiming>; 2],
    waited_until: Option<Instant>,
) -> Duration {
    let longest = jobs
        .iter()
        .flatten()
        .map(|j| j.start.saturating_duration_since(fork) + j.stage)
        .max()
        .unwrap_or_default();
    let completed = jobs.iter().flatten().map(|j| j.end).max();
    match (waited_until, completed) {
        (Some(wait), Some(end)) => longest + wait.saturating_duration_since(end),
        (Some(wait), None) => wait.saturating_duration_since(fork),
        _ => longest,
    }
}

pub(super) struct HarmonicsJob {
    pub(super) tail: HarmonicTail,
    pub(super) signal: Vec<f64>,
    frames: usize,
    padding: usize,
    volume: f64,
    pub(super) timing: Option<WorkTiming>,
    timed: bool,
}

impl LaneWork for HarmonicsJob {
    fn run(&mut self) {
        let start = (self.timed && self.padding < self.frames).then(Instant::now);
        if self.padding < self.frames
            && let Some(harm) = &mut self.tail.harmonics
        {
            harm.set_master_volume_db(self.volume);
        }
        self.tail.process(
            &mut self.signal[..self.frames],
            start.is_some(),
            self.padding,
        );
        self.timing = start.map(|start| WorkTiming {
            start,
            end: Instant::now(),
            stage: self.tail.circuit_time.total,
            class_ab: self.tail.circuit_time.class_ab,
        });
    }
}

pub(super) struct StageOverlap {
    pub(super) upsampler_pool: Arc<LanePool>,
    /// When Harmonics shares state, the pipeline runs the queued stereo block
    /// on the audio thread while both upsampler lanes are dispatched.
    pub(super) jobs: Option<[Lane<HarmonicsJob>; 2]>,
    pub(super) block_frames: usize,
    ring: [Vec<f64>; 2],
    pos: usize,
    /// The ring is logically empty until this many zeros have gone out.
    /// A reset never has to clear its storage on the audio thread.
    padding: usize,
    right_submitted: bool,
    pub(super) started_at: Option<Instant>,
}

impl StageOverlap {
    pub(super) fn new(
        pool: &Arc<LanePool>,
        block_frames: usize,
        delay: usize,
        tails: Option<[HarmonicTail; 2]>,
        timed: bool,
    ) -> Self {
        Self {
            upsampler_pool: Arc::clone(pool),
            jobs: tails.map(|tails| {
                tails.map(|tail| {
                    Lane::new(HarmonicsJob {
                        tail,
                        signal: touched_vec(delay),
                        frames: 0,
                        padding: 0,
                        volume: f64::NAN,
                        timing: None,
                        timed,
                    })
                })
            }),
            block_frames,
            ring: std::array::from_fn(|_| touched_vec(delay)),
            pos: 0,
            padding: delay,
            right_submitted: false,
            started_at: None,
        }
    }

    pub(super) fn delay(&self) -> usize {
        self.ring[0].len()
    }

    /// Move the compatible pre-Harmonics signal, leaving the incoming
    /// jobs and their Harmonics models in place.
    pub(super) fn take_queued_input(&mut self, from: &mut Self) -> bool {
        if self.delay() != from.delay() {
            return false;
        }
        std::mem::swap(&mut self.ring, &mut from.ring);
        std::mem::swap(&mut self.pos, &mut from.pos);
        std::mem::swap(&mut self.padding, &mut from.padding);
        true
    }

    pub(super) fn idle_tails_mut(&mut self) -> impl Iterator<Item = &mut HarmonicTail> {
        self.jobs
            .iter_mut()
            .flatten()
            .map(|lane| &mut lane.get_mut().expect("idle Harmonics job").tail)
    }

    pub(super) fn unprimed_frames(&self) -> usize {
        self.padding
    }

    pub(super) fn all_idle(&self) -> bool {
        self.jobs.iter().flatten().all(Lane::is_idle)
    }

    pub(super) fn poisoned(&self) -> bool {
        self.jobs.iter().flatten().any(Lane::is_poisoned)
    }

    pub(super) fn reset(&mut self) -> bool {
        self.pos = 0;
        self.padding = self.ring[0].len();
        let mut idle = true;
        for lane in self.jobs.iter_mut().flatten() {
            if let Some(job) = lane.get_mut() {
                if let Some(harm) = &mut job.tail.harmonics {
                    harm.reset();
                }
            } else {
                idle = false;
            }
        }
        idle
    }

    pub(super) fn read_queued(&self, channel: usize, out: &mut [f64]) {
        read_queued(&self.ring[channel], self.pos, self.padding, out);
    }

    pub(super) fn start(
        &mut self,
        channels: &LanePool,
        input_hp: &mut InputHighPassSnapshot,
        frames: usize,
        volume: f64,
        tap: bool,
        cap: Option<audivane_protocol::ipc::ClassAbWorkCap>,
    ) {
        let Some(jobs) = &mut self.jobs else {
            return;
        };
        let padding = frames.min(self.padding);
        for (lane, ring) in jobs.iter_mut().zip(&self.ring) {
            let job = lane.get_mut().expect("a ready pipeline holds every job");
            read_queued(ring, self.pos, padding, &mut job.signal[..frames]);
            job.frames = frames;
            job.padding = padding;
            job.volume = volume;
            job.tail.tap = tap;
            if let (Some(harm), Some(level)) = (&mut job.tail.harmonics, cap) {
                harm.set_class_ab_work_cap(level);
            }
            job.timing = None;
        }
        self.right_submitted = padding < frames && channels.is_idle(0) && {
            let right = jobs[1].get_mut().expect("a ready pipeline holds every job");
            if let Some(harmonics) = &right.tail.harmonics {
                input_hp.capture(harmonics);
            }
            channels.submit(0, &mut jobs[1])
        };
    }

    pub(super) fn run_local(&mut self, channels: &LanePool, frames: usize) {
        let Some(jobs) = &mut self.jobs else {
            return;
        };
        jobs[0].run_here();
        if !self.right_submitted {
            if self.padding < frames {
                channels.note_inline();
            }
            jobs[1].run_here();
        }
    }

    pub(super) fn wait(
        &self,
        channels: &LanePool,
        deadline: Instant,
        exposed_wait: &mut Option<Instant>,
    ) -> bool {
        let Some([_, right]) = &self.jobs else {
            return true;
        };
        if right.is_idle() {
            return true;
        }
        let back = channels.wait(0, right, deadline);
        if self.started_at.is_some() {
            *exposed_wait = Some(Instant::now());
        }
        back
    }

    pub(super) fn replace(&mut self, channel: usize, samples: &[f64]) {
        let ring = &mut self.ring[channel];
        let first = samples.len().min(ring.len() - self.pos);
        ring[self.pos..self.pos + first].copy_from_slice(&samples[..first]);
        ring[..samples.len() - first].copy_from_slice(&samples[first..]);
    }

    pub(super) fn advance(&mut self, frames: usize) {
        self.pos = (self.pos + frames) % self.ring[0].len();
        self.padding = self.padding.saturating_sub(frames);
    }
}

fn read_queued(ring: &[f64], pos: usize, padding: usize, out: &mut [f64]) {
    let padding = padding.min(out.len());
    if padding < out.len() {
        let first = out.len().min(ring.len() - pos);
        let (head, wrap) = out.split_at_mut(first);
        head.copy_from_slice(&ring[pos..pos + first]);
        wrap.copy_from_slice(&ring[..wrap.len()]);
    }
    out[..padding].fill(0.0);
}

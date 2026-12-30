//! A wired chassis's right channel on worker 0 of the chain's pool.
//!
//! The envelope is the chassis's only link between the channels, and a
//! wired clip's draws need only the input and private copies of the two
//! current histories ([`WiredClip::predict_demand`]). So the callback
//! first finds the envelope before every frame of the block, then hands
//! the right channel's whole block to the worker as one job while it
//! renders the left. Each channel runs the frames and flushes of the
//! general loop on the same envelope values, so the result is the same,
//! bit for bit.
//!
//! The job works on a replica: its own bank and clip state copied from
//! the right channel, its own input and envelope. The live right channel
//! stays untouched until the job is back clean. A refused, late or
//! poisoned job's channel renders inline from the live state on the
//! callback's own envelope copy, and a stale job's results are never
//! read. When the job may go to the worker, and how a stall backs off,
//! is the shared admission policy's ([`Admission`]).

use super::FittedSupply;
use super::wired::{WiredLeaf, wired_frame};
use crate::chain::touched_vec;
use crate::chain::workers::{Lane, LanePool, LaneWork};
use crate::harmonics::INPUT_LIMIT;
use crate::harmonics::bank::ChebyshevBank;
use crate::harmonics::circuit::{Admission, FeedbackWork};
use crate::harmonics::follow::SUB;
use crate::harmonics::layer::clip::wired::{CurrentHistory, WiredClip};
use crate::harmonics::layer::clip::{ClipCore, ClipState};
use crate::harmonics::process::{clamp_reach, series_sample};
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The share of the callback's period kept for the stages after this
/// one: the wait for the job ends early enough to replay the right
/// channel inline (as long as the left took) and still leave them this.
const DOWNSTREAM_SHARE: f64 = 0.1;

/// The right channel's block: a replica of its bank and clip state, its
/// input and the envelope before each frame.
struct RightJob {
    core: ClipCore,
    bank: ChebyshevBank,
    state: ClipState,
    samples: Vec<f64>,
    envelope: Vec<f64>,
    frames: usize,
    pos: usize,
}

impl LaneWork for RightJob {
    fn run(&mut self) {
        let clip = self.core.wired().expect("a wired clip replica");
        render_channel(
            &mut self.bank,
            1,
            &clip,
            &mut self.state,
            &mut self.samples[..self.frames],
            &self.envelope[..self.frames],
            self.pos,
        );
    }
}

struct Configured {
    pool: Arc<LanePool>,
    lane: Lane<RightJob>,
    admission: Admission,
    /// The callback's own envelope: the left channel's, and the right's
    /// when it replays inline.
    envelope: Vec<f64>,
    /// When the chain started this callback ([`super::Harmonics::start_fitted_supply_callback`]).
    callback_start: Option<Instant>,
    /// A wait for the job this long, whatever the period (tests).
    #[cfg(test)]
    patience: Option<Duration>,
}

/// The worker of one attached stage (none: the stage renders inline).
#[derive(Default)]
pub(super) struct Worker(Option<Box<Configured>>);

// Only the stage that attached the pool owns its lane and buffers: a copy
// renders inline.
impl Clone for Worker {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl fmt::Debug for Worker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FittedWorker")
            .field("attached", &self.0.is_some())
            .finish()
    }
}

impl Worker {
    /// Prepare the job for blocks of up to `frames` (off the audio
    /// thread: it allocates and touches the buffers).
    pub(super) fn attach(&mut self, pool: &Arc<LanePool>, leaf: &WiredLeaf<'_>, frames: usize) {
        self.0 = Some(Box::new(Configured {
            pool: Arc::clone(pool),
            lane: Lane::new(RightJob {
                core: leaf.clip.to_core(),
                bank: leaf.bank.clone(),
                state: *leaf.states[1],
                samples: touched_vec(frames),
                envelope: touched_vec(frames),
                frames: 0,
                pos: 0,
            }),
            admission: Admission::default(),
            envelope: touched_vec(frames),
            callback_start: None,
            #[cfg(test)]
            patience: None,
        }));
    }

    pub(super) fn is_attached(&self) -> bool {
        self.0.is_some()
    }

    pub(super) fn start_callback(&mut self, at: Instant) {
        if let Some(w) = self.0.as_deref_mut() {
            w.callback_start = Some(at);
        }
    }

    pub(super) fn take_callback_start(&mut self) -> Option<Instant> {
        self.0.as_deref_mut()?.callback_start.take()
    }

    pub(super) fn take_outcome(&mut self) -> FeedbackWork {
        self.0
            .as_deref_mut()
            .map_or(FeedbackWork::Normal, |w| w.admission.take_outcome())
    }

    /// Wait this long for a job, whatever the period (tests).
    #[cfg(test)]
    pub(super) fn set_patience(&mut self, patience: Option<Duration>) {
        if let Some(w) = self.0.as_deref_mut() {
            w.patience = patience;
        }
    }

    /// The admission state (tests).
    #[cfg(test)]
    pub(super) fn admission(&mut self) -> Option<&mut Admission> {
        Some(&mut self.0.as_deref_mut()?.admission)
    }
}

impl FittedSupply {
    /// The block with its right channel on the worker. `false`: no worker
    /// or not admitted, and nothing ran (the caller renders the block).
    pub(super) fn run_split(
        &mut self,
        leaf: WiredLeaf<'_>,
        channels: [&mut [f64]; 2],
        callback_start: Option<Instant>,
    ) -> bool {
        // Out of `self` for the block: a pointer move, no allocation.
        let Some(mut worker) = self.worker.0.take() else {
            return false;
        };
        let ran = self.split(&mut worker, leaf, channels, callback_start);
        self.worker.0 = Some(worker);
        ran
    }

    fn split(
        &mut self,
        w: &mut Configured,
        leaf: WiredLeaf<'_>,
        [left, right]: [&mut [f64]; 2],
        callback_start: Option<Instant>,
    ) -> bool {
        let entered = Instant::now();
        let frames = left.len();
        if frames != right.len()
            || frames > w.envelope.len()
            || !w.admission.admit(&w.pool, &w.lane, frames)
        {
            return false;
        }
        let Some(job) = w.lane.get_mut() else {
            w.admission.fell_back();
            return false;
        };
        let WiredLeaf {
            bank,
            clip,
            states: [sl, sr],
        } = leaf;
        let envelope = &mut w.envelope[..frames];
        let after = self.predict(
            &clip,
            [sl.current_history(), sr.current_history()],
            [&*left, &*right],
            envelope,
        );
        job.envelope[..frames].copy_from_slice(envelope);
        job.samples[..frames].copy_from_slice(right);
        job.state = *sr;
        job.bank.copy_channel_from(1, bank);
        job.frames = frames;
        job.pos = self.pos;
        if !w.pool.submit(0, &mut w.lane) {
            w.admission.fell_back();
            return false;
        }
        let submitted = Instant::now();
        render_channel(bank, 0, &clip, sl, left, envelope, self.pos);
        let deadline = job_deadline(
            frames as f64 / self.rate,
            callback_start.unwrap_or(entered),
            submitted,
        );
        #[cfg(test)]
        let deadline = w.patience.map_or(deadline, |p| submitted + p);
        let back = w.pool.wait(0, &w.lane, deadline);
        if back && !w.lane.is_poisoned() {
            let job = w.lane.get_mut().expect("returned fitted supply lane");
            right.copy_from_slice(&job.samples[..frames]);
            *sr = job.state;
            bank.copy_channel_from(1, &job.bank);
            w.admission.finished(false);
            #[cfg(feature = "test-worker-sync")]
            w.pool
                .stats()
                .test_feedback_replies
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            #[cfg(test)]
            {
                self.ran = super::Ran::Worker;
            }
        } else {
            if back {
                w.admission.fell_back();
            } else {
                w.admission.stalled();
            }
            w.pool.note_inline();
            render_channel(bank, 1, &clip, sr, right, envelope, self.pos);
            #[cfg(test)]
            {
                self.ran = super::Ran::Replayed;
            }
        }
        self.envelope = after;
        self.pos = (self.pos + frames) % SUB;
        true
    }

    /// The envelope the general loop holds before each frame of a stereo
    /// block, from copies `cur` of both channels' current histories, into
    /// `envelope`; the envelope after the block. Live state stays as it is.
    pub(super) fn predict(
        &self,
        clip: &WiredClip<'_>,
        mut cur: [CurrentHistory; 2],
        [left, right]: [&[f64]; 2],
        envelope: &mut [f64],
    ) -> f64 {
        let mut e = self.envelope;
        let mut pos = self.pos;
        for ((&l, &r), before) in left.iter().zip(right).zip(envelope) {
            *before = e;
            let mut draw = 0.0;
            draw += clip.predict_demand(&mut cur[0], detector_input(l));
            draw += clip.predict_demand(&mut cur[1], detector_input(r));
            e = self.next_envelope(e, draw);
            pos += 1;
            if pos == SUB {
                pos = 0;
                for history in &mut cur {
                    clip.flush_prediction(history);
                }
            }
        }
        e
    }
}

/// The latest the callback waits for its job: half the period from the
/// submission ([`Admission::job_wait`]), and no later than leaves the
/// callback time to replay the right channel (as long as the left took)
/// and run the stages after this one.
fn job_deadline(period_s: f64, callback_start: Instant, submitted: Instant) -> Instant {
    let period = Duration::from_secs_f64(period_s);
    let left = submitted.elapsed();
    let budget = callback_start + period.mul_f64(1.0 - DOWNSTREAM_SHARE);
    let latest = budget.checked_sub(left).unwrap_or(submitted);
    (submitted + Admission::job_wait(period)).min(latest)
}

/// A clip's input from the stage's input `x`, as its group takes it
/// ([`wired_frame`]).
#[inline(always)]
fn detector_input(mut x: f64) -> f64 {
    let mut raw = [0.0];
    clamp_reach(series_sample(&mut x), &mut raw, INPUT_LIMIT);
    raw[0]
}

/// Channel `c` of a stereo block on the envelope before each frame, from
/// flush position `pos`: the general loop's frames and flushes for this
/// channel alone.
fn render_channel(
    bank: &mut ChebyshevBank,
    c: usize,
    clip: &WiredClip<'_>,
    st: &mut ClipState,
    samples: &mut [f64],
    envelope: &[f64],
    mut pos: usize,
) {
    for (x, &e) in samples.iter_mut().zip(envelope) {
        wired_frame(bank, c, clip, st, x, e);
        pos += 1;
        if pos == SUB {
            pos = 0;
            bank.end_block(c);
            clip.end_block(st);
        }
    }
}

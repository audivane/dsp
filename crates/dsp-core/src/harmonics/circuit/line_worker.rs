//! Block-parallel processing for an independent stereo line stage in a
//! graph that stays on the callback for its shared power-amp rails: the
//! right channel's whole callback as one [`LanePool`] job. When the job
//! may go to the worker, how long the callback waits for it and how a
//! stall backs off is the shared admission policy's ([`super::admission`]).
//! A late or poisoned job's channel renders inline from the callback's own
//! history and counts as an inline run. Custom circuits use the same lane
//! with their player copied in and out ([`custom::play::Player`]); during a
//! live swap the copy is refused and the channel renders inline.

use super::admission::{Admission, FeedbackWork};
use super::channel::Channel;
use super::{Amp, Built, Calibration, custom};
use crate::chain::workers::{Lane, LanePool, LaneWork};
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

type Gain = Option<(f64, f64, f64)>;

struct LineJob {
    built: Arc<Built>,
    channel: Channel,
    samples: Vec<f64>,
    frames: usize,
    calibration: Calibration,
    gain: Gain,
}

impl LaneWork for LineJob {
    fn run(&mut self) {
        self.channel.render_channel(
            &self.built,
            self.calibration,
            &mut self.gain,
            &mut self.samples[..self.frames],
        );
    }
}

struct Configured {
    pool: Arc<LanePool>,
    lane: Lane<LineJob>,
    admission: Admission,
}

#[derive(Default)]
pub(super) struct Worker(Option<Box<Configured>>);

// Only the chain that attached the pool owns its lane and buffers.
impl Clone for Worker {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl fmt::Debug for Worker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LineWorker")
            .field("attached", &self.0.is_some())
            .finish()
    }
}

impl Worker {
    pub(super) fn take_outcome(&mut self) -> FeedbackWork {
        self.0
            .as_deref_mut()
            .map_or(FeedbackWork::Normal, |worker| {
                worker.admission.take_outcome()
            })
    }

    /// A job lane is configured.
    pub(super) fn attached(&self) -> bool {
        self.0.is_some()
    }

    /// Hand a finished custom live swap's job copy (`player`'s spare) to
    /// the job, whose old player goes back in its place to retire. False
    /// while the job is out (a stalled lane): try again next block.
    /// Real-time safe.
    pub(super) fn adopt_custom_spare(&mut self, player: &mut custom::play::Player) -> bool {
        let Some(worker) = self.0.as_deref_mut() else {
            return false;
        };
        let Some(job) = worker.lane.get_mut() else {
            return false;
        };
        let Amp::Custom(job_player) = &mut job.channel.solver.amp else {
            return false;
        };
        let latch = std::sync::Arc::clone(player.latch());
        let Some(spare) = player.spare_waiting() else {
            return false;
        };
        job_player.adopt_spare(spare, &latch);
        true
    }

    /// Tests: the live revision the job's custom player plays (`None`:
    /// no job, out, or not custom).
    #[cfg(test)]
    pub(super) fn job_custom_revision(&mut self) -> Option<u64> {
        let job = self.0.as_deref_mut()?.lane.get_mut()?;
        match &job.channel.solver.amp {
            Amp::Custom(p) => Some(p.revision()),
            _ => None,
        }
    }

    pub(super) fn configure(
        &mut self,
        pool: &Arc<LanePool>,
        built: &Arc<Built>,
        calibration: Calibration,
        right: &Channel,
        frames: usize,
    ) {
        self.0 = Some(Box::new(Configured {
            pool: Arc::clone(pool),
            lane: Lane::new(LineJob {
                built: Arc::clone(built),
                channel: right.clone(),
                samples: vec![0.0; frames],
                frames: 0,
                calibration,
                gain: None,
            }),
            admission: Admission::default(),
        }));
    }

    pub(super) fn render(
        &mut self,
        built: &Built,
        channels: &mut [Channel],
        samples: &mut [&mut [f64]],
        calibration: Calibration,
        gain: &mut Gain,
    ) -> bool {
        let (Some(worker), [left, right], [a, b]) = (self.0.as_deref_mut(), channels, samples)
        else {
            return false;
        };
        if a.len() != b.len() || !worker.admission.admit(&worker.pool, &worker.lane, b.len()) {
            return false;
        }
        let Some(job) = worker.lane.get_mut() else {
            return false;
        };
        if b.len() > job.samples.len() || !copy_state(&mut job.channel, right) {
            return false;
        }
        job.samples[..b.len()].copy_from_slice(b);
        job.frames = b.len();
        job.calibration = calibration;
        job.gain = *gain;
        let period = Duration::from_secs_f64(b.len() as f64 / built.output_rate);
        let deadline = Instant::now() + Admission::job_wait(period);
        if !worker.pool.submit(0, &mut worker.lane) {
            return false;
        }

        // The active stage and the job share immutable netlist data. Keep
        // the local right history intact until the job's output is back.
        let mut left_gain = *gain;
        left.render_channel(built, calibration, &mut left_gain, a);
        let back = worker.pool.wait(0, &worker.lane, deadline);
        if back && !worker.lane.is_poisoned() {
            let job = worker.lane.get_mut().expect("returned line lane");
            assert!(copy_state(right, &job.channel));
            b.copy_from_slice(&job.samples[..job.frames]);
            *gain = job.gain;
            worker.admission.finished(false);
        } else {
            if back {
                worker.admission.fell_back();
            } else {
                worker.admission.stalled();
            }
            worker.pool.note_inline();
            right.render_channel(built, calibration, gain, b);
        }
        true
    }
}

fn copy_state(to: &mut Channel, from: &Channel) -> bool {
    if !to.copy_line_history(from) {
        return false;
    }
    match (&mut to.solver.amp, &from.solver.amp) {
        (Amp::LineStage(to_amp), Amp::LineStage(from_amp)) => to_amp.stats = from_amp.stats,
        // The player copy carried its counters.
        (Amp::Custom(_), Amp::Custom(_)) => {}
        _ => unreachable!("line worker"),
    }
    to.solver.failed = from.solver.failed;
    to.solver.skipped = from.solver.skipped;
    to.solver.resets = from.solver.resets;
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harmonics::circuit::{CircuitStage, HarmonicsCircuit};
    use crate::worker_gate::{pausable_pool, worker_fence};
    use audivane_protocol::circuit::LINE_STAGE_REFERENCE;
    use audivane_protocol::{CircuitModel, CircuitSolverRate, LoadRef};

    /// The worker is held (gated, not slept) through block 2's deadline:
    /// that block renders the right channel inline from its own history,
    /// the stall backs off the worker for the next blocks, and every block
    /// matches the serial render.
    #[test]
    fn parallel_line_stage_keeps_the_serial_history_after_a_delayed_worker() {
        let (pool, armed, release) = pausable_pool();
        let model = HarmonicsCircuit {
            solver_rate: CircuitSolverRate::Standard,
            line_input: None,
            input_network: None,
            model: CircuitModel::LineStage(LINE_STAGE_REFERENCE),
        };
        let rate = 192_000.0;
        let mut worker = CircuitStage::new_wired(
            &model,
            &LoadRef::Resistor { ohm: 10_000.0 },
            None,
            None,
            rate,
            2,
            2,
        )
        .unwrap();
        let mut serial = worker.clone();
        worker.attach_independent_line_worker(&pool, 1536);
        for (block, len) in [1024, 512, 128, 1536, 80, 960].into_iter().enumerate() {
            if block == 2 {
                // Earlier jobs are back, so block 2 hands the lane over.
                worker_fence(&pool, 0, Some(Arc::clone(&armed)));
            }
            let tone = |phase: f64| {
                (0..len)
                    .map(|n| 0.6 * (n as f64 * 0.653 + phase + block as f64).sin())
                    .collect::<Vec<_>>()
            };
            let (mut left, mut right) = (tone(0.0), tone(1.2));
            let (mut reference_l, mut reference_r) = (left.clone(), right.clone());
            worker.process(&mut [&mut left, &mut right]);
            if block == 2 {
                release.send(()).unwrap();
            }
            serial.process(&mut [&mut reference_l, &mut reference_r]);
            assert_eq!(left, reference_l);
            assert_eq!(right, reference_r);
        }
        assert!(
            pool.stats()
                .inline_runs
                .load(std::sync::atomic::Ordering::Relaxed)
                > 0
        );
        let line = worker.line_worker.0.as_deref().unwrap();
        assert!(line.admission.backing_off());
    }
}

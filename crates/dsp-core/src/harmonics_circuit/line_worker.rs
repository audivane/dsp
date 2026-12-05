//! Block-parallel processing for an independent stereo line stage in a
//! graph that stays on the callback for its shared power-amp rails.

use super::{Amp, Built, Calibration, Channel};
use crate::workers::{Lane, LanePool, LaneWork};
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
        if a.len() != b.len() || a.len() < 64 || !worker.pool.is_idle(0) {
            return false;
        }
        if !worker.lane.is_idle() || worker.lane.is_poisoned() {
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
        let deadline =
            Instant::now() + Duration::from_secs_f64(0.5 * b.len() as f64 / built.output_rate);
        if !worker.pool.submit(0, &mut worker.lane) {
            return false;
        }

        // The active stage and the job share immutable netlist data. Keep
        // the local right history intact until the job's output is back.
        let mut left_gain = *gain;
        left.render_channel(built, calibration, &mut left_gain, a);
        if worker.pool.wait(0, &worker.lane, deadline) && !worker.lane.is_poisoned() {
            let job = worker.lane.get_mut().expect("returned line lane");
            assert!(copy_state(right, &job.channel));
            b.copy_from_slice(&job.samples[..job.frames]);
            *gain = job.gain;
        } else {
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
    let (Amp::LineStage(to_amp), Amp::LineStage(from_amp)) = (&mut to.solver.amp, &from.solver.amp)
    else {
        unreachable!("line worker");
    };
    to_amp.stats = from_amp.stats;
    to.solver.failed = from.solver.failed;
    to.solver.skipped = from.solver.skipped;
    to.solver.resets = from.solver.resets;
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harmonics_circuit::{CircuitStage, HarmonicsCircuit};
    use audivane_protocol::circuit::LINE_STAGE_REFERENCE;
    use audivane_protocol::{CircuitModel, CircuitSolverRate, LoadRef};

    #[test]
    fn parallel_line_stage_keeps_the_serial_history_after_a_delayed_worker() {
        let pool = LanePool::spawn(1, |_| ()).unwrap();
        assert!(pool.wait_started(Duration::from_secs(1)));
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
                pool.stall_next(0, Duration::from_millis(30));
            }
            let tone = |phase: f64| {
                (0..len)
                    .map(|n| 0.6 * (n as f64 * 0.653 + phase + block as f64).sin())
                    .collect::<Vec<_>>()
            };
            let (mut left, mut right) = (tone(0.0), tone(1.2));
            let (mut reference_l, mut reference_r) = (left.clone(), right.clone());
            worker.process(&mut [&mut left, &mut right]);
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
    }
}

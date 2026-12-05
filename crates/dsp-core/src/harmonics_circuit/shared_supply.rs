//! Sample-synchronous chassis rail for two signal lanes.

use super::{Amp, CircuitStage, SolverLane, limit_source};

type Rails = [f64; 2];

impl Amp {
    pub(super) fn rail_voltage(&self) -> Option<Rails> {
        let one = |v| [v, 0.0];
        match self {
            Self::SeTriode(amp) => amp.supply_voltage().map(one),
            Self::LineStage(amp) => amp.supply_voltage().map(one),
            Self::PpTriode(amp) => Some(one(amp.supply_voltage())),
            Self::PpPentode(amp) => Some(one(amp.supply_voltage())),
            Self::SsFeedback(amp) => Some(amp.rail()),
            Self::Mosfet(amp) => amp.supply_voltage(),
            _ => None,
        }
    }

    pub(super) fn shared_draw(&self) -> (Rails, Rails) {
        let one = |(last, idle)| ([last, 0.0], [idle, 0.0]);
        match self {
            Self::SeTriode(amp) => one((amp.last_supply_draw(), amp.idle_supply_draw())),
            Self::LineStage(amp) => one(amp.supply_draw()),
            Self::PpTriode(amp) => one((amp.last_supply_draw(), amp.idle_supply_draw())),
            Self::PpPentode(amp) => one((amp.last_supply_draw(), amp.idle_supply_draw())),
            Self::Mosfet(amp) => amp.supply_draw(),
            Self::SsFeedback(amp) => amp.draw(),
            _ => unreachable!("a shared-rail solver has a draw port"),
        }
    }

    pub(super) fn advance_rail(&mut self, draw: Rails) {
        match self {
            Self::SeTriode(amp) => amp.advance_shared_supply(draw[0]),
            Self::LineStage(amp) => amp.advance_shared_supply(draw[0]),
            Self::PpTriode(amp) => amp.advance_shared_supply(draw[0]),
            Self::PpPentode(amp) => amp.advance_shared_supply(draw[0]),
            Self::Mosfet(amp) => amp.advance_shared_supply(draw),
            Self::SsFeedback(amp) => amp.advance_supply(draw),
            _ => unreachable!("a shared-rail solver has a supply port"),
        }
    }

    pub(super) fn skipped_local_supply(&mut self) {
        match self {
            Self::SeTriode(amp) => amp.skipped(),
            Self::PpTriode(amp) => amp.skipped(),
            Self::PpPentode(amp) => amp.skipped(),
            Self::LineStage(amp) => amp.skipped(),
            Self::Mosfet(amp) => amp.skipped(),
            _ => {}
        }
    }

    pub(super) fn step_with_rail(
        &mut self,
        input: f64,
        lag: usize,
        cap: usize,
        limit: usize,
        rail: Option<Rails>,
    ) -> (Option<f64>, usize) {
        match (self, rail) {
            (Self::SeTriode(amp), Some(rail)) => {
                amp.tick_with_rail(input, lag, cap, limit, Some(rail[0]))
            }
            (Self::LineStage(amp), Some(rail)) => {
                amp.tick_with_rail(input, lag, cap, limit, Some(rail[0]))
            }
            (Self::PpTriode(amp), Some(rail)) => {
                amp.tick_with_rail(input, lag, cap, limit, Some(rail[0]))
            }
            (Self::PpPentode(amp), Some(rail)) => {
                amp.tick_with_rail(input, lag, cap, limit, Some(rail[0]))
            }
            (Self::SsFeedback(amp), Some(rail)) => {
                let (out, used, _) =
                    amp.tick_normalized(input, Some(rail), cap.min(limit), usize::MAX);
                (out, used)
            }
            (Self::Mosfet(amp), Some(rail)) => {
                amp.tick_with_rail(input, lag, cap, limit, Some(rail))
            }
            (amp, _) => amp.tick(input, lag, cap, limit),
        }
    }
}

impl SolverLane {
    pub(super) fn same_feedback_state(&self, other: &Self) -> bool {
        let (Amp::SsFeedback(a), Amp::SsFeedback(b)) = (&self.amp, &other.amp) else {
            return false;
        };
        self.credit == other.credit
            && self.work_cap.same_state(&other.work_cap)
            && self.overload_credit == other.overload_credit
            && self.overload_drive == other.overload_drive
            && self.overload_limited == other.overload_limited
            && a.same_signal_state(b)
    }

    /// The cumulative solve counters, which are not part of the state.
    pub(super) fn counters(&self) -> Counters {
        let Amp::SsFeedback(amp) = &self.amp else {
            unreachable!("feedback amp lane")
        };
        Counters {
            skipped: self.skipped,
            failed: self.failed,
            denials: self.work_cap.denials,
            stats: amp.stats,
            #[cfg(any(test, feature = "classab-research"))]
            work: self.work_cap.total,
        }
    }

    fn set_counters(&mut self, counters: Counters) {
        let Amp::SsFeedback(amp) = &mut self.amp else {
            unreachable!("feedback amp lane")
        };
        self.skipped = counters.skipped;
        self.failed = counters.failed;
        self.work_cap.denials = counters.denials;
        amp.stats = counters.stats;
        #[cfg(any(test, feature = "classab-research"))]
        {
            self.work_cap.total = counters.work;
        }
    }

    /// Take `other`'s state after one solve served both lanes since
    /// `since` (`other`'s counters then): this lane keeps its own counters
    /// and adds what the shared solve counted.
    pub(super) fn sync_feedback_state(&mut self, other: &Self, since: Counters) {
        let own = self.counters();
        self.copy_feedback_state(other);
        self.set_counters(own.plus(other.counters(), since));
    }

    pub(super) fn adaptive_feedback(&self) -> bool {
        matches!(&self.amp, Amp::SsFeedback(amp) if amp.adaptive_overload())
    }

    pub(super) fn feedback_rail_work_limited(&self) -> bool {
        self.overload_limited
            || matches!(&self.amp, Amp::SsFeedback(amp) if amp.overload_rendering())
    }

    pub(super) fn copy_feedback_state(&mut self, other: &Self) {
        let (Amp::SsFeedback(to), Amp::SsFeedback(from)) = (&mut self.amp, &other.amp) else {
            unreachable!("synchronized feedback amp lanes")
        };
        to.copy_signal_state(from);
        self.credit = other.credit;
        self.work_cap.clone_from(&other.work_cap);
        self.refill = other.refill;
        self.reserve = other.reserve;
        self.overload_credit = other.overload_credit;
        self.overload_drive = other.overload_drive;
        self.overload_refill = other.overload_refill;
        self.overload_limited = other.overload_limited;
        self.skipped = other.skipped;
        self.failed = other.failed;
    }
}

/// A feedback lane's cumulative solve counters.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Counters {
    skipped: u64,
    failed: u64,
    denials: u64,
    stats: super::se_triode::Stats,
    #[cfg(any(test, feature = "classab-research"))]
    work: u64,
}

impl Counters {
    /// These counters plus what `now` gained since `since`.
    fn plus(self, now: Self, since: Self) -> Self {
        let add = |own: u64, now: u64, since: u64| own + (now - since);
        let (s, n, b) = (self.stats, now.stats, since.stats);
        Self {
            skipped: add(self.skipped, now.skipped, since.skipped),
            failed: add(self.failed, now.failed, since.failed),
            denials: add(self.denials, now.denials, since.denials),
            #[cfg(any(test, feature = "classab-research"))]
            work: add(self.work, now.work, since.work),
            stats: super::se_triode::Stats {
                full: add(s.full, n.full, b.full),
                halves: add(s.halves, n.halves, b.halves),
                quarters: add(s.quarters, n.quarters, b.quarters),
                supers: add(s.supers, n.supers, b.supers),
                held: add(s.held, n.held, b.held),
                // A peak the shared solve raised is this lane's too; one
                // it only carried over from before is not.
                max_iter: if n.max_iter > b.max_iter {
                    s.max_iter.max(n.max_iter)
                } else {
                    s.max_iter
                },
                iters: add(s.iters, n.iters, b.iters),
                clipped: add(s.clipped, n.clipped, b.clipped),
            },
        }
    }
}

fn step(
    a: &mut SolverLane,
    b: &mut SolverLane,
    inputs: [f64; 2],
    idle_lanes: usize,
    synchronized: &mut bool,
) -> [f64; 2] {
    let rail = a.amp.rail_voltage().expect("shared chassis rail");
    if *synchronized {
        if inputs[0].to_bits() == inputs[1].to_bits() {
            let y = a.sample_at_rail(inputs[0], Some(rail));
            let (current, idle) = a.amp.shared_draw();
            a.amp.advance_rail(std::array::from_fn(|i| {
                current[i] + current[i] + idle[i] * idle_lanes as f64
            }));
            return [y; 2];
        }
        // The first different solver input starts from the common point.
        b.copy_feedback_state(a);
        *synchronized = false;
    }
    let out = [
        a.sample_at_rail(inputs[0], Some(rail)),
        b.sample_at_rail(inputs[1], Some(rail)),
    ];
    let (current_a, idle) = a.amp.shared_draw();
    let (current_b, _) = b.amp.shared_draw();
    a.amp.advance_rail(std::array::from_fn(|i| {
        current_a[i] + current_b[i] + idle[i] * idle_lanes as f64
    }));
    out
}

impl CircuitStage {
    pub(crate) fn shares_channel_state(&self) -> bool {
        self.shared_rail_channels > 1 && self.chans.len() > 1
    }

    #[cfg(test)]
    pub(crate) fn feedback_supply(&self) -> (f64, Rails) {
        let Amp::SsFeedback(amp) = &self.chans[0].solver.amp else {
            panic!("feedback circuit required");
        };
        (amp.mains_phase(), amp.rail())
    }

    pub(crate) fn is_feedback_chassis(&self) -> bool {
        self.shares_channel_state() && matches!(self.built.amp, Amp::SsFeedback(_))
    }

    pub(crate) fn attach_independent_line_worker(
        &mut self,
        pool: &std::sync::Arc<crate::workers::LanePool>,
        frames: usize,
    ) {
        if !self.shares_channel_state()
            && matches!(self.built.amp, Amp::LineStage(_))
            && let [_, right] = self.chans.as_slice()
        {
            self.line_worker
                .configure(pool, &self.built, self.calibration, right, frames);
        }
    }

    /// Both channels of a shared-rail chassis, one solver sample at a time.
    /// A Class AB chassis couples its lanes by sub-block instead
    /// ([`super::class_ab`]).
    pub(super) fn process_shared_rail(&mut self, left: &mut [f64], right: &mut [f64]) {
        if self.class_ab.is_some() {
            self.process_class_ab(left, right);
            return;
        }
        let [a, b] = self.chans.as_mut_slice() else {
            unreachable!("shared stereo stage")
        };
        debug_assert!(a.source_drive.is_none(), "Class AB drive qualification");
        let built = &self.built;
        let delay = self.calibration;
        let controls = self.follow.as_ref().map(|f| (f.g, f.target, f.coef));
        let (mut gain_a, mut gain_b) = (controls, controls);
        let mut synchronized = a.solver.same_feedback_state(&b.solver);
        let frames = left.len().max(right.len());
        let idle_lanes = self.shared_rail_channels - 2;
        for i in 0..frames {
            let (ga_in, ga_out) = a.next_gain(&mut gain_a);
            let (gb_in, gb_out) = b.next_gain(&mut gain_b);
            let calibrated = |sample: f64, gain: f64| {
                let sample = if sample.is_finite() { sample } else { 0.0 };
                sample * delay.input * gain
            };
            let input = [
                calibrated(left.get(i).copied().unwrap_or(0.0), ga_in),
                calibrated(right.get(i).copied().unwrap_or(0.0), gb_in),
            ];
            let input = input.map(|sample| limit_source(sample, built.source_scale));
            let [ya, yb] = a.rs.tick_pair(&mut b.rs, input, |input| {
                step(
                    &mut a.solver,
                    &mut b.solver,
                    input,
                    idle_lanes,
                    &mut synchronized,
                )
            });
            let out_a = a.finish_sample(built, ya, ga_out) * delay.output;
            let out_b = b.finish_sample(built, yb, gb_out) * delay.output;
            if let Some(y) = left.get_mut(i) {
                *y = out_a;
            }
            if let Some(y) = right.get_mut(i) {
                *y = out_b;
            }
        }
        if synchronized {
            b.solver.copy_feedback_state(&a.solver);
        }
        if let (Some(f), Some((gain, _, _))) = (&mut self.follow, gain_a) {
            f.g = gain;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{HarmonicsCircuit, pp_pentode, pp_triode, ss_feedback};
    use super::*;
    use crate::output_stage::Load;
    use audivane_protocol::{
        LoadRef, PpPentodeCircuit,
        circuit::{PP_OUTPUT_TRANSFORMER, PP_SILICON_SUPPLY, PP_TRIODE_REFERENCE, PP_TUBE_SUPPLY},
    };

    /// The feedback circuit runs at its minimum tier, Standard.
    const FEEDBACK_RATE: f64 = 192_000.0;

    fn stereo_feedback() -> CircuitStage {
        use audivane_protocol::{CircuitModel, CircuitSolverRate};
        let model = HarmonicsCircuit {
            solver_rate: CircuitSolverRate::Standard,
            line_input: None,
            input_network: None,
            model: CircuitModel::SsFeedback(ss_feedback::REFERENCE),
        };
        CircuitStage::new_wired(
            &model,
            &LoadRef::Resistor { ohm: 4.0 },
            None,
            None,
            48_000.0,
            2,
            2,
        )
        .unwrap()
    }

    #[test]
    fn playback_fades_and_recovers_from_empty_solver_credit() {
        use audivane_protocol::circuit::{
            LINE_STAGE_REFERENCE, MOSFET_FOLLOWER_REFERENCE, OTL_REFERENCE, SE_TRIODE_REFERENCE,
        };
        use audivane_protocol::{CircuitModel, CircuitSolverRate, circuit_preset};
        use std::f64::consts::{FRAC_PI_2, TAU};

        let pp_pentode = circuit_preset("pp_pentode_silicon")
            .unwrap()
            .circuit
            .model
            .clone();
        let rectified_set = circuit_preset("se_triode_tube_clc")
            .unwrap()
            .circuit
            .model
            .clone();
        let rate = 192_000.0;
        for (name, model, load, line_input) in [
            (
                "SET",
                CircuitModel::SeTriode(SE_TRIODE_REFERENCE),
                8.0,
                None,
            ),
            ("rectified SET", rectified_set, 8.0, None),
            (
                "push-pull triode",
                CircuitModel::PpTriode(PP_TRIODE_REFERENCE),
                8.0,
                None,
            ),
            ("push-pull pentode", pp_pentode, 8.0, None),
            (
                "line stage",
                CircuitModel::LineStage(LINE_STAGE_REFERENCE),
                100_000.0,
                None,
            ),
            ("OTL", CircuitModel::LineStage(OTL_REFERENCE), 300.0, None),
            (
                "class A",
                CircuitModel::MosfetFollower(MOSFET_FOLLOWER_REFERENCE),
                8.0,
                None,
            ),
            (
                "feedback",
                CircuitModel::SsFeedback(ss_feedback::REFERENCE),
                8.0,
                None,
            ),
            (
                "connected line and MOSFET",
                CircuitModel::MosfetFollower(MOSFET_FOLLOWER_REFERENCE),
                8.0,
                Some(LINE_STAGE_REFERENCE),
            ),
        ] {
            let setup = HarmonicsCircuit {
                solver_rate: CircuitSolverRate::Output,
                line_input,
                input_network: None,
                model,
            };
            let mut stage = CircuitStage::new_wired(
                &setup,
                &LoadRef::Resistor { ohm: load },
                None,
                None,
                rate,
                2,
                2,
            )
            .unwrap_or_else(|err| panic!("{name}: {err}"));
            let tone = |n: usize, phase: f64| 0.15 * (TAU * 1000.0 * n as f64 / rate + phase).sin();
            let mut at = 0;
            let mut render = |stage: &mut CircuitStage, frames| {
                let mut left: Vec<_> = (at..at + frames).map(|n| tone(n, 0.0)).collect();
                let mut right: Vec<_> = (at..at + frames).map(|n| tone(n, FRAC_PI_2)).collect();
                at += frames;
                stage.process(&mut [&mut left, &mut right]);
                [left, right]
            };
            let before = render(&mut stage, 2400);
            for lane in &mut stage.chans {
                lane.solver.credit = -8.0;
            }
            let after = render(&mut stage, 9600);
            assert!(stage.solve_stats().skipped >= 2, "{name}");
            for (before, after) in before.iter().zip(&after) {
                let last = *before.last().unwrap();
                assert!(
                    (last - after[0]).abs() < 1e-12,
                    "{name}: {last} -> {}",
                    after[0]
                );
                let peak = |samples: &[f64]| samples.iter().map(|v| v.abs()).fold(0.0, f64::max);
                let before_peak = peak(&before[before.len() - 960..]);
                let after_peak = peak(after);
                assert!(after.iter().all(|v| v.is_finite()), "{name}");
                assert!(
                    after_peak <= (1.5 * before_peak).max(0.3),
                    "{name}: peak {after_peak} after {before_peak}"
                );
                let resumed = peak(&after[after.len() - 960..]);
                assert!(
                    (0.85..1.15).contains(&(resumed / before_peak)),
                    "{name}: resumed peak {resumed} after {before_peak}"
                );
            }
        }
    }

    #[test]
    fn shared_feedback_solve_matches_two_lanes_when_the_inputs_separate() {
        let stage = stereo_feedback();
        let mut reference = stage.clone();
        let mut actual = stage;
        let [a, b] = actual.chans.as_mut_slice() else {
            unreachable!()
        };
        let [left, right] = reference.chans.as_mut_slice() else {
            unreachable!()
        };
        for block in 0..8 {
            let mut synchronized = a.solver.same_feedback_state(&b.solver);
            assert_eq!(synchronized, block <= 2);
            for i in 0..128 {
                let time = (block * 128 + i) as f64 / FEEDBACK_RATE;
                let x = (std::f64::consts::TAU * 17_000.0 * time).sin();
                let y = if block < 2 || block == 2 && i < 64 {
                    x
                } else {
                    x * -0.7
                };
                let want = step(&mut left.solver, &mut right.solver, [x, y], 0, &mut false);
                let got = step(&mut a.solver, &mut b.solver, [x, y], 0, &mut synchronized);
                assert_eq!(got, want);
            }
            if synchronized {
                b.solver.copy_feedback_state(&a.solver);
            }
        }
        assert_eq!(a.solver.amp.rail_voltage(), left.solver.amp.rail_voltage());
        assert_eq!(a.solver.amp.stats(), left.solver.amp.stats());
        assert_eq!(b.solver.amp.stats(), right.solver.amp.stats());
    }

    #[test]
    fn idle_rail_uses_total_chassis_current() {
        let load = Load::from_ref(&LoadRef::Resistor { ohm: 8.0 }).unwrap();
        let hz = 48_000.0;
        let pentode = |supply, channels| {
            pp_pentode::Amp::new_for_chassis(
                &PpPentodeCircuit {
                    supply,
                    transformer: PP_OUTPUT_TRANSFORMER,
                    screen_feed_ohm: 2200.0,
                },
                &load,
                hz,
                channels,
            )
            .unwrap()
            .supply_voltage()
        };
        let triode = |channels| {
            pp_triode::Amp::new_for_chassis(&PP_TRIODE_REFERENCE, &load, hz, channels)
                .unwrap()
                .supply_voltage()
        };
        for (name, mono, stereo) in [
            (
                "silicon PP pentode",
                pentode(PP_SILICON_SUPPLY, 1),
                pentode(PP_SILICON_SUPPLY, 2),
            ),
            (
                "tube PP pentode",
                pentode(PP_TUBE_SUPPLY, 1),
                pentode(PP_TUBE_SUPPLY, 2),
            ),
            ("PP triode", triode(1), triode(2)),
        ] {
            eprintln!("{name}: {mono:.2} V mono, {stereo:.2} V stereo");
            assert!(stereo < mono && stereo > 200.0);
        }
    }
}

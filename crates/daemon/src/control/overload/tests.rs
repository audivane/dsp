//! Tests for the overload fallback.

use super::sample::{GOOD_AFTER, LOADED_SAMPLES, SETTLE};
use super::*;
use crate::api::{VarispeedHold, VarispeedRequest};
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::{EngineConfig, OverloadAction, OverloadReport};
use audivane_protocol::{RateTarget, UpsamplerConfig};

fn circuit_auto(preset: &str) -> EngineConfig {
    use audivane_protocol::{CircuitSolverRate, circuit_preset, harmonics_system};

    let mut cfg = heavy();
    cfg.chain.upsampler.target = RateTarget::Ratio(4);
    let mut h = harmonics_system("tube_output_stage").unwrap().to_config();
    let mut circuit = circuit_preset(preset).unwrap().circuit.clone();
    circuit.solver_rate = CircuitSolverRate::Auto;
    *h.active_circuits_mut().next().unwrap() = circuit;
    cfg.chain.harmonics = Some(h);
    cfg
}

fn circuit_rig(cfg: &EngineConfig) -> Rig {
    let mut rig = Rig::new(cfg);
    rig.s.wanted = true;
    rig.s.output_rate = 192_000;
    rig.s.ratio = RateRatio::integer(4);
    rig.s.stage_load = Some(crate::api::StageLoad {
        upsampler: 0.12,
        circuit: 0.65,
        class_ab: 0.0,
    });
    rig
}

#[test]
fn auto_reduces_qualified_solver_after_sustained_playback_pressure() {
    use audivane_protocol::CircuitSolverRate;

    for (preset, source, factor) in [
        ("line_stage", 48_000, 2),
        ("line_stage", 44_100, 8),
        ("line_stage", 48_000, 4),
        ("line_stage_tube_clc", 48_000, 16),
        ("line_stage_tube_clc", 44_100, 16),
    ] {
        let mut cfg = circuit_auto(preset);
        cfg.chain.upsampler.target = RateTarget::Ratio(factor);
        let solver = |c: &EngineConfig| {
            c.chain
                .harmonics
                .as_ref()
                .unwrap()
                .active_circuit()
                .unwrap()
                .solver_rate
        };
        let mut rig = circuit_rig(&cfg);
        rig.s.source_rate = source;
        rig.s.output_rate = source * factor;
        rig.s.ratio = RateRatio::integer(factor);
        rig.feed(&cfg, SETTLE, 0.6, 0, everything_plays);
        rig.feed(&cfg, LOADED_SAMPLES - 1, 1.1, 0, everything_plays);
        assert!(rig.reports.is_empty());
        rig.feed(&cfg, 1, 1.1, 0, everything_plays);
        assert_eq!(rig.actions(), [OverloadAction::CircuitSolverRate]);
        let report = rig.sup.report().unwrap();
        assert_eq!(report.solver_rate_hz, Some(source * 2));
        assert_eq!(report.output_rate, source * factor);
        assert!(!report.applied);
        assert_eq!(solver(&cfg), CircuitSolverRate::Auto);
        let running = rig.running.as_ref().unwrap();
        assert_eq!(solver(running), CircuitSolverRate::Reduced);
        assert_eq!(running.auto_solver_landing, Some((source, source * factor)));
        assert_eq!(running.chain.upsampler, cfg.chain.upsampler);
        let timing = rig.s.stage_load.take();
        rig.feed(&cfg, 1, 0.6, 0, everything_plays);
        assert!(
            !rig.sup.report().unwrap().applied,
            "warm-up has no stage timing"
        );
        rig.s.stage_load = timing;
        rig.feed(&cfg, 1, 0.6, 0, everything_plays);
        assert!(rig.sup.report().unwrap().applied);

        // Direct can take over and leave the same rates and saved episode.
        let applied_at = |playing_dsp, generation| {
            rig.sup
                .report_at(playing_dsp, source, source * factor, generation)
                .unwrap()
                .applied
        };
        assert!(applied_at(true, rig.s.chain_generation));
        assert!(!applied_at(false, rig.s.chain_generation));
        assert!(!applied_at(true, rig.s.chain_generation - 1));
        assert!(applied_at(true, rig.s.chain_generation));

        // A new source family starts at its own Standard rate. A solver
        // overload does not mark the outgoing upsampling rate over budget.
        rig.s.source_rate = if source == 48_000 { 44_100 } else { 48_000 };
        rig.s.output_rate = rig.s.source_rate * factor;
        rig.feed(&cfg, 1, 0.6, 0, everything_plays);
        assert!(rig.sup.report().is_none());
        assert!(rig.sup.tripped_rates(&cfg).is_empty());
        assert_eq!(
            solver(rig.running.as_ref().unwrap()),
            CircuitSolverRate::Auto
        );
    }

    // With A/B on there is no stage timing: A/B goes off, then Auto retries the solver step and
    // a new side B restores.
    {
        use audivane_protocol::ipc::AbConfig;

        let mut cfg = circuit_auto("line_stage");
        cfg.ab = Some(AbConfig::chain(audivane_protocol::ChainConfig::neutral()));
        let mut rig = circuit_rig(&cfg);
        rig.s.stage_load = None;
        rig.feed(&cfg, SETTLE + LOADED_SAMPLES, 1.1, 0, everything_plays);
        assert_eq!(rig.actions(), [OverloadAction::AbOff]);

        let upsampler = cfg.chain.upsampler.clone();
        rig.refuse = Some(|c| c.chain.upsampler != circuit_auto("line_stage").chain.upsampler);
        rig.s.stage_load = Some(crate::api::StageLoad {
            upsampler: 0.8,
            circuit: 0.2,
            class_ab: 0.0,
        });
        rig.feed(&cfg, SETTLE + LOADED_SAMPLES + 1, 1.1, 0, everything_plays);
        assert_eq!(
            rig.actions(),
            [OverloadAction::AbOff, OverloadAction::CircuitSolverRate]
        );
        assert_eq!(rig.running.as_ref().unwrap().chain.upsampler, upsampler);

        let mut b = audivane_protocol::ChainConfig::neutral();
        b.crossfeed = Some(Default::default());
        cfg.ab = Some(AbConfig::chain(b));
        assert!(rig.edit(&cfg).unwrap());
        assert_eq!(rig.running.as_ref(), Some(&cfg));
        assert!(rig.sup.report().is_none());
    }

    // A refused Auto step falls through to the upsampler and keeps the next step's rate scope.
    {
        use audivane_protocol::CircuitSolverRate;

        let cfg = circuit_auto("line_stage");
        let mut rig = circuit_rig(&cfg);
        rig.s.stage_load.as_mut().unwrap().upsampler = 0.0;
        rig.refuse = Some(|cfg| {
            cfg.chain
                .harmonics
                .as_ref()
                .and_then(|h| h.active_circuit())
                .is_some_and(|c| c.solver_rate == CircuitSolverRate::Reduced)
        });
        rig.feed(&cfg, SETTLE + LOADED_SAMPLES, 1.1, 0, everything_plays);
        assert_eq!(rig.actions(), [OverloadAction::UpsamplerOff]);

        rig.s.source_rate = 44_100;
        rig.s.output_rate = 44_100;
        rig.s.ratio = RateRatio::ONE;
        rig.feed(&cfg, 1, 0.5, 0, everything_plays);
        assert!(rig.sup.report().is_none());
        assert_eq!(rig.running.as_ref(), Some(&cfg));
        assert!(rig.sup.tripped_rates(&cfg).contains(&48_000));
    }

    // Underruns alone wait for stage evidence; a fixed tier edit clears the report.
    {
        use audivane_protocol::CircuitSolverRate;

        let cfg = circuit_auto("line_stage");
        let mut rig = circuit_rig(&cfg);
        rig.feed(&cfg, SETTLE / 2, 0.6, 0, everything_plays);
        rig.feed(&cfg, LOADED_SAMPLES - 1, 0.9, 1, everything_plays);
        assert!(rig.reports.is_empty());
        rig.feed(&cfg, 1, 0.9, 1, everything_plays);
        assert_eq!(rig.actions(), [OverloadAction::CircuitSolverRate]);

        let mut fixed = cfg.clone();
        fixed
            .chain
            .harmonics
            .as_mut()
            .unwrap()
            .active_circuits_mut()
            .next()
            .unwrap()
            .solver_rate = CircuitSolverRate::High;
        assert!(rig.edit(&fixed).unwrap());
        assert_eq!(rig.running.as_ref(), Some(&fixed));
        assert!(rig.sup.report().is_none());
    }

    // A period spanning several polls still counts its stage timing.
    {
        let mut cfg = circuit_auto("line_stage");
        cfg.chain.upsampler.target = RateTarget::Off;
        let mut rig = circuit_rig(&cfg);
        rig.s.running = true;
        rig.s.ratio = RateRatio::ONE;
        rig.s.output_rate = rig.s.source_rate;
        rig.s.load = 1.1;
        for i in 0..SETTLE + LOADED_SAMPLES + 1 {
            rig.s.stage_load = (i % 2 == 0).then(|| {
                rig.s.periods += 1;
                crate::api::StageLoad {
                    upsampler: 0.0,
                    circuit: 1.1,
                    class_ab: 0.0,
                }
            });
            let step = rig.sup.observe(rig.s, &cfg, &everything_plays);
            rig.handle(step, &cfg, everything_plays);
        }
        assert_eq!(rig.actions(), [OverloadAction::CircuitSolverRate]);
    }

    // Unqualified or fixed circuits and missing timings never take the solver step.
    {
        use audivane_protocol::CircuitSolverRate;

        let mut configs = [
            circuit_auto("line_stage"),
            circuit_auto("line_stage"),
            circuit_auto("line_stage"),
            circuit_auto("line_stage"),
            circuit_auto("otl_headphone"),
            circuit_auto("mosfet_class_a_se"),
        ];
        for (cfg, fixed) in configs.iter_mut().zip([
            CircuitSolverRate::Standard,
            CircuitSolverRate::Low,
            CircuitSolverRate::High,
            CircuitSolverRate::Highest,
        ]) {
            cfg.chain
                .harmonics
                .as_mut()
                .unwrap()
                .active_circuits_mut()
                .next()
                .unwrap()
                .solver_rate = fixed;
        }
        for cfg in &configs {
            let mut rig = circuit_rig(cfg);
            rig.s.stage_load.as_mut().unwrap().upsampler = 0.02;
            rig.feed(cfg, SETTLE + LOADED_SAMPLES, 1.1, 0, everything_plays);
            assert_eq!(rig.actions(), [OverloadAction::UpsamplerOff]);
        }

        let cfg = circuit_auto("line_stage");
        let mut rig = circuit_rig(&cfg);
        rig.s.stage_load = None;
        rig.feed(&cfg, SETTLE + LOADED_SAMPLES, 1.1, 0, everything_plays);
        assert_eq!(rig.actions(), [OverloadAction::UpsamplerOff]);
    }
}

#[test]
fn auto_prefers_the_dominant_upsampler_and_can_keep_both_reductions() {
    let cfg = circuit_auto("line_stage");
    let mut rig = circuit_rig(&cfg);
    rig.s.stage_load = Some(crate::api::StageLoad {
        upsampler: 0.7,
        circuit: 0.2,
        class_ab: 0.0,
    });
    rig.feed(&cfg, SETTLE + LOADED_SAMPLES, 1.1, 0, everything_plays);
    assert_eq!(rig.actions(), [OverloadAction::LightUpsampler]);
    let light_up = rig.running.as_ref().unwrap().chain.upsampler.clone();
    assert_ne!(light_up, cfg.chain.upsampler);
    assert_eq!(light_up.target, cfg.chain.upsampler.target);

    rig.s.stage_load = Some(crate::api::StageLoad {
        upsampler: 0.02,
        circuit: 0.8,
        class_ab: 0.0,
    });
    rig.feed(&cfg, SETTLE + LOADED_SAMPLES + 1, 1.1, 0, everything_plays);
    assert_eq!(
        rig.actions(),
        [
            OverloadAction::LightUpsampler,
            OverloadAction::CircuitSolverRate
        ]
    );
    assert_eq!(rig.running.as_ref().unwrap().chain.upsampler, light_up);

    let mut rig = circuit_rig(&cfg);
    rig.s.stage_load = Some(crate::api::StageLoad {
        upsampler: 0.7,
        circuit: 0.2,
        class_ab: 0.0,
    });
    rig.refuse = Some(|c| c.chain.upsampler != circuit_auto("line_stage").chain.upsampler);
    rig.feed(&cfg, SETTLE + LOADED_SAMPLES, 1.1, 0, everything_plays);
    assert_eq!(rig.actions(), [OverloadAction::CircuitSolverRate]);
    assert_eq!(
        rig.running.as_ref().unwrap().chain.upsampler,
        cfg.chain.upsampler
    );
}

#[test]
fn a_hot_circuit_at_its_floor_is_reported_and_kept() {
    let mut cfg = heavy();
    cfg.chain.upsampler.target = RateTarget::Ratio(4);
    cfg.chain.harmonics = Some(
        audivane_protocol::harmonics_system("class_ab_ss_amp")
            .unwrap()
            .to_config(),
    );
    let mut rig = circuit_rig(&cfg);
    rig.s.source_rate = 48_000;
    rig.feed(&cfg, SETTLE + LOADED_SAMPLES, 1.1, 0, everything_plays);
    assert_eq!(rig.actions(), [OverloadAction::CircuitFloor]);
    let report = rig.sup.floor_report().unwrap().clone();
    assert!(report.applied);
    assert_eq!(report.stage, "harmonics");
    assert!(report.message.contains("Standard"), "{}", report.message);
    assert_eq!(rig.running.as_ref(), Some(&cfg), "nothing was switched");

    // Still hot: no second notice and no step.
    rig.feed(&cfg, LOADED_SAMPLES, 1.1, 0, everything_plays);
    assert_eq!(rig.actions(), [OverloadAction::CircuitFloor]);
    assert_eq!(rig.running.as_ref(), Some(&cfg));

    // The notice lasts until the request or the output rate changes.
    assert!(!rig.sup.clear_stale_floor_notice(&cfg, rig.s.cap_landing()));
    rig.s.output_rate = 176_400;
    assert!(rig.sup.clear_stale_floor_notice(&cfg, rig.s.cap_landing()));
    assert!(rig.sup.floor_report().is_none());

    // Match output at the floor's rate is kept too, and its notice shows beside A/B off.
    {
        use audivane_protocol::CircuitSolverRate;
        use audivane_protocol::ipc::AbConfig;

        let mut cfg = heavy();
        cfg.chain.upsampler.target = RateTarget::Ratio(4);
        let mut h = audivane_protocol::harmonics_system("class_ab_ss_amp")
            .unwrap()
            .to_config();
        for circuit in h.active_circuits_mut() {
            circuit.solver_rate = CircuitSolverRate::Output;
        }
        cfg.chain.harmonics = Some(h);
        // 192 kHz output: Match output solves at the Standard floor's rate.
        let mut rig = circuit_rig(&cfg);
        rig.s.source_rate = 48_000;
        rig.feed(&cfg, SETTLE + LOADED_SAMPLES, 1.1, 0, everything_plays);
        assert_eq!(rig.actions(), [OverloadAction::CircuitFloor]);
        assert_eq!(rig.running.as_ref(), Some(&cfg), "no legacy step ran");

        // With A/B on there is no stage timing: A/B goes off first, and the
        // floor notice then shows beside that step instead of under it. The
        // pair was saved and its chain A was timed too slow since (a restart
        // lands it): the engine refuses that circuit to an edit, never to the
        // A/B off step, whose chain A is the same.
        let mut ab = cfg.clone();
        ab.ab = Some(AbConfig::chain(cfg.chain.clone()));
        let mut rig = circuit_rig(&ab);
        rig.admission = Some(|c| c.chain.harmonics.as_ref().is_some_and(|h| h.is_active()));
        assert!(rig.edit(&ab).is_err(), "the timing refuses the edit");
        rig.s.source_rate = 48_000;
        let timing = rig.s.stage_load.take();
        rig.feed(&ab, SETTLE + LOADED_SAMPLES, 1.1, 0, everything_plays);
        assert_eq!(rig.actions(), [OverloadAction::AbOff]);
        assert_eq!(rig.running.as_ref().map(|c| c.ab.is_none()), Some(true));
        rig.s.stage_load = timing;
        rig.feed(&ab, SETTLE + LOADED_SAMPLES + 1, 1.1, 0, everything_plays);
        assert_eq!(rig.sup.report().unwrap().action, OverloadAction::AbOff);
        assert_eq!(
            rig.sup.floor_report().unwrap().action,
            OverloadAction::CircuitFloor
        );
    }
}

#[test]
fn auto_master_keeps_follower_chains_and_device_landings() {
    use audivane_protocol::ipc::FollowerConfig;

    let mut cfg = circuit_auto("line_stage");
    cfg.outputs.followers = vec![
        FollowerConfig::new("hw:CARD=USB,DEV=0"),
        FollowerConfig {
            chain_patch: Some(serde_json::json!({"upsampler": {"target": RateTarget::Ratio(2)}})),
            ..FollowerConfig::new("hw:CARD=OTHER,DEV=0")
        },
    ];
    let mut rig = circuit_rig(&cfg);
    rig.s.stage_load = Some(crate::api::StageLoad {
        upsampler: 0.7,
        circuit: 0.2,
        class_ab: 0.0,
    });
    rig.feed(&cfg, SETTLE + LOADED_SAMPLES, 1.1, 0, everything_plays);
    assert_eq!(rig.actions(), [OverloadAction::LightUpsampler]);

    rig.s.stage_load = Some(crate::api::StageLoad {
        upsampler: 0.02,
        circuit: 0.8,
        class_ab: 0.0,
    });
    rig.feed(&cfg, SETTLE + LOADED_SAMPLES + 1, 1.1, 0, everything_plays);
    assert_eq!(
        rig.actions().last(),
        Some(&OverloadAction::CircuitSolverRate)
    );
    rig.feed(&cfg, 2 * SETTLE + LOADED_SAMPLES, 1.1, 0, everything_plays);
    assert_eq!(
        rig.actions().len(),
        2,
        "keep all outputs playing their chains"
    );

    let running = rig.running.as_ref().unwrap();
    assert_eq!(running.outputs, cfg.outputs);
    assert_eq!(running.chain.upsampler.target, cfg.chain.upsampler.target);
    assert!(running.dsp_enabled);
    for (i, f) in cfg.outputs.followers.iter().enumerate() {
        assert_eq!(
            crate::control::follower_chain::chain(running, f, i),
            crate::control::follower_chain::chain(&cfg, f, i),
        );
        assert!(crate::control::follower_chain::chain(running, f, i).is_ok());
    }
    let wire = serde_json::to_value(running).unwrap();
    assert!(wire.get("follower_upsampler").is_none());
    assert!(wire.get("auto_solver_landing").is_none());
    fn circuit_wire(wire: &serde_json::Value) -> &serde_json::Value {
        wire["chain"]["harmonics"]["devices"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|device| device.get("circuit"))
            .unwrap()
    }
    assert!(circuit_wire(&wire).get("solver_rate").is_none());
    let requested_wire = serde_json::to_value(&cfg).unwrap();
    assert_eq!(circuit_wire(&requested_wire)["solver_rate"], "auto");

    cfg.outputs.max_followers = u32::MAX;
    assert!(
        !rig.edit(&cfg).unwrap(),
        "unused capacity must keep the fallback"
    );
    cfg.outputs.max_followers = 1;
    cfg.outputs.park_excess();
    assert!(rig.edit(&cfg).unwrap(), "playing membership changed");
}

#[test]
fn a_fixed_main_overload_does_not_override_an_auto_follower() {
    use audivane_protocol::{CircuitSolverRate, ipc::FollowerConfig};

    let mut cfg = circuit_auto("line_stage");
    let h = cfg.chain.harmonics.as_mut().unwrap();
    let patch = serde_json::json!({"harmonics": h});
    h.active_circuits_mut().next().unwrap().solver_rate = CircuitSolverRate::High;
    let mut rig = circuit_rig(&cfg);
    rig.s.stage_load = None;
    rig.feed(&cfg, SETTLE + LOADED_SAMPLES, 1.1, 0, everything_plays);
    assert_eq!(rig.actions(), [OverloadAction::UpsamplerOff]);

    cfg.outputs.followers.push(FollowerConfig {
        chain_patch: Some(patch),
        ..FollowerConfig::new("hw:CARD=USB,DEV=0")
    });
    cfg.outputs.max_followers = 0;
    cfg.outputs.park_excess();
    assert!(
        !rig.edit(&cfg).unwrap(),
        "parked Auto must not end fallback"
    );
    cfg.outputs.max_followers = 1;
    assert!(rig.edit(&cfg).unwrap());
    assert_eq!(rig.running.as_ref(), Some(&cfg));
    rig.feed(&cfg, SETTLE + 2 * LOADED_SAMPLES, 1.1, 0, everything_plays);
    assert_eq!(rig.actions(), [OverloadAction::UpsamplerOff]);
    assert!(rig.sup.report().is_none());
}

fn manual_up(target: RateTarget, taps: usize) -> UpsamplerConfig {
    audivane_dsp_core::upsampling::resample::ManualConfig {
        target,
        taps,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap()
}

fn heavy() -> EngineConfig {
    let mut cfg = EngineConfig::default();
    cfg.chain.upsampler = manual_up(RateTarget::Ratio(16), 4 << 20);
    cfg
}

fn light() -> EngineConfig {
    let mut cfg = EngineConfig::default();
    cfg.chain.upsampler = manual_up(RateTarget::Ratio(4), 4095);
    cfg
}

fn everything_plays(_: &EngineConfig) -> Landing {
    Landing::Plays
}

/// A device with only rates above the bypass resampler's (or with
/// `bypass_resampler: pipewire`): only upsampling plays.
fn only_high_rates(cfg: &EngineConfig) -> Landing {
    if cfg.dsp_enabled && cfg.chain.upsampler.target != RateTarget::Off {
        Landing::Plays
    } else {
        Landing::None
    }
}

/// A DAC that plays only 48 kHz: nothing upsampled lands, x1 and DSP
/// off do.
fn only_48k(cfg: &EngineConfig) -> Landing {
    if cfg.dsp_enabled && cfg.chain.upsampler.target != RateTarget::Off {
        Landing::None
    } else {
        Landing::Plays
    }
}

/// A device that plays the request ([`heavy`]) and nothing lighter.
fn only_the_request(cfg: &EngineConfig) -> Landing {
    if *cfg == heavy() {
        Landing::Plays
    } else {
        Landing::None
    }
}

/// A test engine: runs what it is given, as the next generation; the
/// chain lands at once unless `lag` is set.
struct Rig {
    sup: Supervisor,
    s: Sample,
    generation: u64,
    running: Option<EngineConfig>,
    reports: Vec<OverloadReport>,
    refuse: Option<fn(&EngineConfig) -> bool>,
    /// The engine's circuit floor admission: refuses client edits only,
    /// never a fallback step or its end (internal rebuilds).
    admission: Option<fn(&EngineConfig) -> bool>,
    lag: bool,
    confirmed: usize,
    exhausted: usize,
    ended: usize,
    /// The varispeed hold the engine was given (as the service syncs
    /// it), and the varispeed steps ended by a new request.
    hold: VarispeedHold,
    vs_ended: usize,
    /// The hold's sequence, and whether the audio thread is slow to
    /// acknowledge it (`ack_lag`: [`Self::ack`] does).
    hold_seq: u64,
    ack_lag: bool,
}

impl Rig {
    fn new(cfg: &EngineConfig) -> Self {
        let mut rig = Self::idle();
        rig.edit(cfg).unwrap();
        rig
    }

    fn idle() -> Self {
        Self {
            sup: Supervisor::default(),
            s: Sample {
                output_rate: 768_000,
                ratio: RateRatio::integer(16),
                source_rate: 48_000,
                ..Sample::default()
            },
            generation: 0,
            running: None,
            reports: Vec::new(),
            refuse: None,
            admission: None,
            lag: false,
            confirmed: 0,
            exhausted: 0,
            ended: 0,
            hold: VarispeedHold::None,
            vs_ended: 0,
            hold_seq: 0,
            ack_lag: false,
        }
    }

    /// The engine takes the fallback's hold: a pinned budget reads
    /// 0.5, a retired stage no longer runs.
    fn sync_hold(&mut self) {
        let seq = self.set_hold(self.sup.varispeed_hold());
        self.sup.note_hold_seq(seq);
    }

    /// As the engine: a new hold takes the next sequence, which the
    /// audio thread acknowledges (at once unless `ack_lag`).
    fn set_hold(&mut self, hold: VarispeedHold) -> u64 {
        if hold != self.hold {
            self.hold_seq += 1;
        }
        if !self.ack_lag {
            self.ack();
        }
        self.hold = hold;
        match self.hold {
            VarispeedHold::None => {}
            VarispeedHold::Budget | VarispeedHold::Unity => self.s.varispeed.budget = 0.5,
            VarispeedHold::Off => self.s.varispeed.running = false,
        }
        self.hold_seq
    }

    /// The audio thread applies the latest hold.
    fn ack(&mut self) {
        self.s.varispeed.hold_ack = self.hold_seq;
    }

    /// A client edit: plan, apply (maybe refused), commit.
    fn edit(&mut self, cfg: &EngineConfig) -> Result<bool, ()> {
        let eff = self.sup.plan(cfg);
        if self.refuse.is_some_and(|r| r(&eff)) || self.admission.is_some_and(|r| r(&eff)) {
            return Err(());
        }
        self.generation += 1;
        self.running = Some(eff);
        if !self.lag {
            self.s.chain_generation = self.generation;
        }
        let ended = self.sup.commit_request(cfg, self.generation);
        self.sync_hold();
        Ok(ended)
    }

    fn handle(&mut self, step: Step, cfg: &EngineConfig, plays: fn(&EngineConfig) -> Landing) {
        self.handle_step(step, cfg, plays);
        self.sync_hold();
    }

    fn handle_step(
        &mut self,
        mut step: Step,
        cfg: &EngineConfig,
        plays: fn(&EngineConfig) -> Landing,
    ) {
        loop {
            match step {
                Step::Nothing => return,
                Step::ClassAbWorkCap { .. } => panic!("cap steps use the RT handshake test"),
                Step::Ended => {
                    self.vs_ended += 1;
                    return;
                }
                Step::Try(t) if t.varispeed_hold().is_some() => {
                    // As the service: no config, the chain's generation
                    // and the hold's sequence.
                    let seq = self.set_hold(t.varispeed_hold().unwrap_or_default());
                    let generation = self.sup.expected_generation();
                    let (_, report) = self.sup.commit_varispeed(t, cfg, generation, seq);
                    self.reports.push(report);
                    return;
                }
                Step::Confirmed => {
                    self.confirmed += 1;
                    return;
                }
                Step::Exhausted { .. } => {
                    self.exhausted += 1;
                    return;
                }
                Step::HoldCustom { .. } => panic!("unexpected custom hold"),
                Step::CircuitFloor { .. } => {
                    self.reports.push(self.sup.floor_report().cloned().unwrap());
                    return;
                }
                Step::End | Step::RateLeft { .. } => {
                    self.generation += 1;
                    self.running = Some(cfg.clone());
                    if !self.lag {
                        self.s.chain_generation = self.generation;
                    }
                    self.sup.end(cfg, self.generation);
                    self.ended += 1;
                    return;
                }
                Step::Try(t) => {
                    let eff = self.sup.config_for(&t, cfg);
                    if self.refuse.is_some_and(|r| r(&eff)) {
                        step = self.sup.rejected(t, cfg, &plays);
                        continue;
                    }
                    self.generation += 1;
                    self.running = Some(eff);
                    if !self.lag {
                        self.s.chain_generation = self.generation;
                    }
                    let (_, report) = self.sup.commit(t, cfg, self.generation);
                    self.reports.push(report);
                    return;
                }
            }
        }
    }

    /// `n` samples at `load`, with `xruns` new underruns per sample out
    /// of `periods` processed.
    fn feed(
        &mut self,
        cfg: &EngineConfig,
        n: usize,
        load: f64,
        xruns: u64,
        plays: fn(&EngineConfig) -> Landing,
    ) {
        for _ in 0..n {
            self.s.running = true;
            self.s.load = load;
            self.s.xrun_events += xruns;
            self.s.periods += 5;
            let step = self.sup.observe(self.s, cfg, &plays);
            self.handle(step, cfg, plays);
        }
    }

    /// A demotion of the audio thread while the chain in effect runs
    /// (the driver publishes its generation with it).
    fn demote(&mut self) {
        self.s.rt_signals += 1;
        self.s.rt_overloads += 1;
        self.s.rt_overload_generation = self.s.chain_generation;
        self.s.rt_overload_hold_seq = self.s.varispeed.hold_ack;
    }

    /// The engine ends in `Error` after an open that failed, and the
    /// driver's probe after it found the device.
    fn fail_open(&mut self) {
        self.s.error = true;
        self.s.running = false;
        self.s.probes += 1;
    }

    /// `n` samples while not playing (the rest of the sample as set).
    fn wait(&mut self, cfg: &EngineConfig, n: usize, plays: fn(&EngineConfig) -> Landing) {
        for _ in 0..n {
            self.s.running = false;
            let step = self.sup.observe(self.s, cfg, &plays);
            self.handle(step, cfg, plays);
        }
    }

    /// The device moves to `ratio` on the same 48 kHz graph rate.
    fn set_ratio(&mut self, ratio: RateRatio) {
        self.s.ratio = ratio;
        self.s.output_rate = ratio.output_rate(48_000).unwrap_or(48_000);
    }

    fn actions(&self) -> Vec<OverloadAction> {
        self.reports.iter().map(|r| r.action).collect()
    }

    fn runs(&self) -> &EngineConfig {
        self.running.as_ref().unwrap()
    }
}

/// Samples to the first trip after an edit, and to the next one after a
/// step (its settling, then a loaded second).
const FIRST: usize = SETTLE / 2 + LOADED_SAMPLES;
const NEXT: usize = SETTLE + LOADED_SAMPLES + 1;

/// Varispeed's stage running at `speed`, the load having lowered its
/// budget to `budget`.
fn varispeed_at(rig: &mut Rig, speed: f64, budget: f64) {
    rig.s.varispeed = VarispeedRequest {
        wanted: true,
        running: true,
        speed,
        budget,
        requests: rig.s.varispeed.requests + 1,
        hold_ack: rig.s.varispeed.hold_ack,
    };
}

#[test]
fn varispeed_steps_come_before_the_chain_s() {
    let cfg = heavy();
    let mut rig = Rig::new(&cfg);
    varispeed_at(&mut rig, 1.5, 0.25);
    rig.feed(&cfg, FIRST, 1.4, 0, everything_plays);
    assert_eq!(rig.actions(), vec![OverloadAction::VarispeedBudget]);
    assert_eq!(rig.hold, VarispeedHold::Budget);
    rig.feed(&cfg, 1, 1.4, 0, everything_plays);
    // No config changes: the step's attempt is the chain that runs.
    assert_eq!(rig.generation, 1);
    assert_eq!(*rig.runs(), cfg);
    assert_eq!(rig.confirmed, 1);
    assert_eq!(rig.reports[0].stage, "varispeed");
    assert!(rig.reports[0].message.contains("half of each period"));
    rig.feed(&cfg, 2 * NEXT, 1.4, 0, everything_plays);
    assert_eq!(
        rig.actions(),
        vec![
            OverloadAction::VarispeedBudget,
            OverloadAction::VarispeedUnity,
            OverloadAction::VarispeedOff,
        ]
    );
    assert_eq!(rig.hold, VarispeedHold::Off);
    assert!(rig.reports[1].message.contains("1.50×"));
    assert!(rig.reports[2].message.contains("even at 1×"));
    assert_eq!(rig.generation, 1);
    // Then the chain's steps, with the stage kept off.
    rig.feed(&cfg, 2 * NEXT, 1.4, 0, everything_plays);
    assert_eq!(
        rig.actions()[3..],
        [OverloadAction::UpsamplerOff, OverloadAction::Bypass]
    );
    assert_eq!(rig.hold, VarispeedHold::Off);
    assert!(
        rig.reports[3]
            .message
            .ends_with("Varispeed stays off while this runs.")
    );
    assert!(!rig.runs().dsp_enabled);
}

#[test]
fn overload_never_drops_the_speaker_trim_or_destination() {
    let mut cfg = heavy();
    cfg.chain.speaker = Some(audivane_protocol::SpeakerConfig {
        enabled: true,
        path: "monitor.json".into(),
        drive_db: -6.,
        trim_db: -24.,
        woofer_db: 0.0,
        tweeter_db: 0.0,
        compensated: true,
    });
    let mut rig = Rig::new(&cfg);
    rig.feed(&cfg, SETTLE / 2 + LOADED_SAMPLES, 1.4, 0, everything_plays);
    rig.feed(&cfg, 2 * NEXT, 1.4, 0, everything_plays);
    assert_eq!(rig.actions(), [OverloadAction::UpsamplerOff]);
    assert_eq!(rig.exhausted, 1);
    assert!(rig.runs().dsp_enabled);
    assert_eq!(rig.runs().chain.speaker, cfg.chain.speaker);
}

#[test]
fn an_existing_ab_off_hold_ends_when_b_inherits_a_live_stage() {
    use audivane_protocol::ipc::{AbB, AbConfig};
    let mut cfg = heavy();
    cfg.ab = Some(AbConfig::new(AbB::Patch(serde_json::json!({}))));
    crate::control::config::normalize_ab(&mut cfg);
    let mut rig = Rig::new(&cfg);
    rig.feed(&cfg, SETTLE / 2 + LOADED_SAMPLES, 1.4, 0, everything_plays);
    assert!(rig.runs().ab.is_none());
    cfg.chain.codec = Some(audivane_protocol::CodecConfig {
        kind: audivane_protocol::LiveCodec::Opus,
        enabled: true,
        kbps: 128,
    });
    crate::control::config::normalize_ab(&mut cfg);
    assert!(rig.sup.plan(&cfg).ab.is_some());
    cfg.ab = Some(AbConfig::chain(audivane_protocol::ChainConfig::neutral()));
    assert!(super::ladder::Level::AbOff.drops_protected_stage(&cfg));
}

#[test]
fn overload_never_substitutes_dry_a_for_b_only_opus() {
    let mut cfg = heavy();
    let mut b = cfg.chain.clone();
    b.codec = Some(audivane_protocol::CodecConfig {
        kind: audivane_protocol::LiveCodec::Opus,
        enabled: true,
        kbps: 96,
    });
    cfg.ab = Some(audivane_protocol::ipc::AbConfig::chain(b));
    let mut rig = Rig::new(&cfg);
    rig.feed(&cfg, SETTLE / 2 + LOADED_SAMPLES, 1.4, 0, everything_plays);
    rig.feed(&cfg, 2 * NEXT, 1.4, 0, everything_plays);
    assert!(rig.runs().dsp_enabled);
    assert_eq!(rig.runs().ab, cfg.ab);
}

#[test]
fn overload_keeps_a_b_only_speaker_and_its_trim() {
    let mut cfg = heavy();
    let mut b = cfg.chain.clone();
    b.speaker = Some(audivane_protocol::SpeakerConfig {
        enabled: true,
        path: "monitor.json".into(),
        drive_db: -6.,
        trim_db: -24.,
        woofer_db: 0.0,
        tweeter_db: 0.0,
        compensated: true,
    });
    cfg.ab = Some(audivane_protocol::ipc::AbConfig::chain(b));
    let mut rig = Rig::new(&cfg);
    rig.feed(&cfg, SETTLE / 2 + LOADED_SAMPLES, 1.4, 0, everything_plays);
    rig.feed(&cfg, 2 * NEXT, 1.4, 0, everything_plays);
    assert!(rig.runs().dsp_enabled);
    assert_eq!(rig.runs().ab, cfg.ab);
}

#[test]
fn a_saved_heavy_config_turns_the_upsampler_off_then_bypasses() {
    let cfg = heavy();
    let mut rig = Rig::new(&cfg);
    // Startup settle, then a second of load over real time.
    rig.feed(&cfg, SETTLE / 2 + LOADED_SAMPLES, 1.4, 0, everything_plays);
    assert_eq!(rig.actions(), [OverloadAction::UpsamplerOff]);
    let report = &rig.reports[0];
    assert_eq!(
        report.message,
        "The engine switched the upsampler off: it needed more CPU than real time allows \
         (load 140%). Your setting is kept; lower the taps or the output rate."
    );
    assert_eq!(report.stage, "upsampler");
    assert!(!report.applied, "published before the chain runs it");
    assert_eq!(rig.runs().chain.upsampler.target, RateTarget::Off);
    assert!(rig.runs().dsp_enabled);
    // The next sample sees the step's chain running: applied.
    rig.set_ratio(RateRatio::ONE);
    rig.feed(&cfg, 1, 0.9, 0, everything_plays);
    assert_eq!(rig.confirmed, 1);
    assert!(rig.sup.report().unwrap().applied);
    // Still overloaded without it (most periods underrun): bypass.
    rig.feed(&cfg, SETTLE + 4, 0.9, 1, everything_plays);
    assert_eq!(
        rig.actions(),
        [OverloadAction::UpsamplerOff, OverloadAction::Bypass]
    );
    assert!(!rig.runs().dsp_enabled);
    // Nothing lighter: logged once, then quiet.
    rig.feed(&cfg, 100, 1.2, 0, everything_plays);
    assert_eq!(rig.exhausted, 1);
}

#[test]
fn falls_back_to_the_last_setting_that_ran() {
    let good = light();
    let mut rig = Rig::new(&good);
    rig.set_ratio(RateRatio::integer(4));
    rig.feed(&good, SETTLE / 2 + GOOD_AFTER, 0.3, 0, everything_plays);
    assert!(rig.reports.is_empty());
    let bad = heavy();
    rig.edit(&bad).unwrap();
    assert_eq!(rig.runs(), &bad);
    rig.set_ratio(RateRatio::integer(16));
    rig.feed(&bad, SETTLE / 2 + LOADED_SAMPLES, 1.5, 0, everything_plays);
    assert_eq!(rig.actions(), [OverloadAction::Reverted]);
    assert_eq!(rig.runs().chain.upsampler, good.chain.upsampler);
    // An EQ edit applies on top of the fallback.
    let mut eq = bad.clone();
    eq.chain.eq = Some(Default::default());
    assert_eq!(rig.edit(&eq), Ok(false));
    assert_eq!(rig.runs().chain.upsampler, good.chain.upsampler);
    assert_eq!(rig.runs().chain.eq, eq.chain.eq);
    // A new upsampler setting ends the fallback.
    let mut retry = eq.clone();
    retry.chain.upsampler = manual_up(RateTarget::Ratio(16), 8191);
    assert_eq!(rig.edit(&retry), Ok(true));
    assert_eq!(rig.runs(), &retry);
    assert_eq!(rig.sup.report(), None);
}

#[test]
fn short_bursts_and_idle_are_not_overloads() {
    let cfg = heavy();
    let mut rig = Rig::new(&cfg);
    rig.feed(&cfg, 10, 0.5, 0, everything_plays);
    rig.feed(&cfg, 5, 1.3, 0, everything_plays);
    rig.feed(&cfg, 50, 0.6, 0, everything_plays);
    // Two underruns (a reopen) are no overload.
    rig.feed(&cfg, 2, 0.6, 1, everything_plays);
    rig.feed(&cfg, 50, 0.6, 0, everything_plays);
    assert!(rig.reports.is_empty());
    // Not running: never judged.
    for _ in 0..50 {
        rig.s.running = false;
        rig.s.load = 2.0;
        assert_eq!(
            rig.sup.observe(rig.s, &cfg, &everything_plays),
            Step::Nothing
        );
    }
}

#[test]
fn reactive_rational_fallback_uses_a_buildable_lighter_form() {
    use audivane_dsp_core::upsampling::cpu_bench::KernelRates;
    let mut cfg = heavy();
    cfg.chain.upsampler.target = RateTarget::Rate(48_000);
    let mut slow = KernelRates::floor();
    // Put both direct and FFT paths over budget.
    for (_, rate) in slow.dot.iter_mut().chain(&mut slow.spectral) {
        *rate = 1.0e6;
    }
    for (_, seconds) in &mut slow.fft {
        *seconds = 1.0e-5;
    }
    let up = landing::reactive_upsampler(&cfg, 44_100, 48_000, Some(&slow)).unwrap();
    assert_eq!(up.target, cfg.chain.upsampler.target);
    let running = ladder::Level::LightUpsampler(Box::new(up)).apply(&cfg);
    assert!(running.chain.upsampler.design.is_some());
    assert_ne!(running.chain.upsampler, cfg.chain.upsampler);
    crate::control::config::chain_builds_at(
        &running,
        44_100,
        RateRatio::from_rates(44_100, 48_000),
    )
    .unwrap();
}

#[test]
fn when_not_even_the_bypass_lands_the_rate_is_kept_with_the_light_filter() {
    // Rates only above what the bypass resampler converts to: the
    // bypass resampler's design at the requested target, with the chain.
    let cfg = heavy();
    let mut rig = Rig::new(&cfg);
    rig.feed(&cfg, SETTLE / 2 + LOADED_SAMPLES, 1.4, 0, only_high_rates);
    assert_eq!(rig.actions(), [OverloadAction::LightUpsampler]);
    let light = cheapest_upsampler(&cfg.chain.upsampler);
    assert_eq!(rig.runs().chain.upsampler, light);
    assert_eq!(light.target, RateTarget::Ratio(16));
    assert_eq!(
        light.preset,
        super::super::config::bypass_upsampler().preset
    );
    assert!(rig.runs().dsp_enabled);
    rig.feed(&cfg, 1 + SETTLE + LOADED_SAMPLES, 1.2, 0, only_high_rates);
    assert_eq!(rig.actions(), [OverloadAction::LightUpsampler]);
    assert_eq!(rig.exhausted, 1);
}

#[test]
fn a_step_that_ends_in_error_moves_to_the_next_one() {
    let cfg = heavy();
    let mut rig = Rig::new(&cfg);
    // The upsampler-off step needs a reopen that fails.
    rig.s.device = 1;
    rig.lag = true;
    rig.feed(&cfg, SETTLE / 2 + LOADED_SAMPLES, 1.4, 0, everything_plays);
    assert_eq!(rig.actions(), [OverloadAction::UpsamplerOff]);
    rig.s.running = false;
    rig.s.error = false;
    let step = rig.sup.observe(rig.s, &cfg, &everything_plays);
    rig.handle(step, &cfg, everything_plays);
    // In error with no probe since (the device not answering): waited.
    rig.s.error = true;
    rig.wait(&cfg, 3 * SETTLE, everything_plays);
    assert_eq!(rig.actions(), [OverloadAction::UpsamplerOff]);
    // The driver's probe after the failed open found the device.
    rig.fail_open();
    let step = rig.sup.observe(rig.s, &cfg, &everything_plays);
    rig.handle(step, &cfg, everything_plays);
    // Next: the bypass path, applied and landing.
    assert_eq!(
        rig.actions(),
        [OverloadAction::UpsamplerOff, OverloadAction::Bypass]
    );
    rig.lag = false;
    rig.s.error = false;
    rig.s.chain_generation = rig.generation;
    let step = rig.sup.observe(rig.s, &cfg, &everything_plays);
    rig.handle(step, &cfg, everything_plays);
    assert_eq!(rig.confirmed, 1);
    assert_eq!(rig.sup.report().unwrap().action, OverloadAction::Bypass);
}

/// Upsampler off, confirmed on a 48 kHz DAC.
fn off_confirmed_on_48k(cfg: &EngineConfig) -> Rig {
    let mut rig = Rig::new(cfg);
    rig.s.device = 1;
    rig.feed(cfg, SETTLE / 2 + LOADED_SAMPLES, 1.4, 0, only_48k);
    assert_eq!(rig.actions(), [OverloadAction::UpsamplerOff]);
    rig.set_ratio(RateRatio::ONE);
    rig.s.output_rate = 48_000;
    rig.feed(cfg, 5, 0.3, 0, only_48k);
    assert_eq!(rig.confirmed, 1);
    rig
}

#[test]
fn only_a_real_demotion_is_an_overload() {
    let cfg = heavy();
    let mut rig = Rig::new(&cfg);
    rig.feed(&cfg, SETTLE / 2, 0.5, 0, everything_plays);
    // Signals that found the thread at normal priority, and demotions
    // the kernel refused: no fallback.
    for _ in 0..50 {
        rig.s.rt_signals += 1;
        rig.s.rt_failed_demotions += 1;
        rig.feed(&cfg, 1, 0.5, 0, everything_plays);
    }
    assert!(rig.reports.is_empty());
    // A real transition to normal priority is.
    rig.demote();
    rig.feed(&cfg, 1, 0.5, 0, everything_plays);
    assert_eq!(rig.actions(), [OverloadAction::UpsamplerOff]);
}

/// Upsampling plays (a revert or the light filter), x1 and DSP off do
/// not.
fn only_upsampling(cfg: &EngineConfig) -> Landing {
    only_high_rates(cfg)
}

#[test]
fn a_replan_tries_every_step_once_then_ends_and_retries_a_refused_end() {
    let (good, bad) = (light(), heavy());
    let mut rig = Rig::new(&good);
    rig.s.device = 1;
    rig.set_ratio(RateRatio::integer(4));
    rig.feed(&good, SETTLE / 2 + GOOD_AFTER, 0.3, 0, everything_plays);
    rig.edit(&bad).unwrap();
    rig.set_ratio(RateRatio::integer(16));
    // Back to the calm setting, still overloaded: upsampler off.
    rig.feed(&bad, SETTLE / 2 + LOADED_SAMPLES, 1.5, 0, everything_plays);
    rig.feed(&bad, 1 + SETTLE + LOADED_SAMPLES, 1.5, 0, everything_plays);
    assert_eq!(
        rig.actions(),
        [OverloadAction::Reverted, OverloadAction::UpsamplerOff]
    );
    rig.feed(&bad, 2, 0.3, 0, everything_plays);
    // A DAC where only upsampling plays: the light filter first ...
    rig.s.device = 2;
    rig.s.probes += 1;
    rig.feed(&bad, 1, 0.3, 0, only_upsampling);
    assert_eq!(rig.actions().last(), Some(&OverloadAction::LightUpsampler));
    // ... whose open fails: the calm setting at the top is tried too.
    rig.fail_open();
    rig.wait(&bad, SETTLE, only_upsampling);
    assert_eq!(rig.actions().last(), Some(&OverloadAction::Reverted));
    // It fails as well: nothing is left on this DAC, the fallback ends.
    rig.fail_open();
    rig.wait(&bad, SETTLE, only_upsampling);
    assert_eq!(rig.actions().len(), 4);
    assert_eq!(rig.ended, 1);
    assert_eq!(rig.sup.report(), None);
    assert_eq!(rig.runs(), &bad);

    // A refused end: kept pending, asked again after the settle.
    let mut rig = off_confirmed_on_48k(&bad);
    rig.s.device = 2;
    assert_eq!(rig.sup.observe(rig.s, &bad, &only_the_request), Step::End);
    assert!(rig.sup.end_refused());
    for _ in 0..SETTLE - 1 {
        assert_eq!(
            rig.sup.observe(rig.s, &bad, &only_the_request),
            Step::Nothing
        );
    }
    assert_eq!(rig.sup.observe(rig.s, &bad, &only_the_request), Step::End);
    assert!(!rig.sup.end_refused(), "logged once in a row");
    assert!(rig.sup.report().is_some());
}

fn custom_fixture(rate: audivane_protocol::CircuitSolverRate) -> (EngineConfig, Sample) {
    let mut cfg = heavy();
    let mut h = crate::harmonics_test_wiring::custom_circuit_config();
    h.active_circuits_mut().next().unwrap().solver_rate = rate;
    cfg.chain.harmonics = Some(h);
    cfg.chain.upsampler.target = RateTarget::Ratio(4);
    let mut s = circuit_rig(&cfg).s;
    s.running = true;
    s.custom_hold_token = 42;
    s.periods = 0;
    s.chain_swap_seq = 1;
    s.load = 1.1;
    (cfg, s)
}

fn custom_window(sup: &mut Supervisor, cfg: &EngineConfig, s: &mut Sample) -> Step {
    if s.periods == 0 {
        assert_eq!(sup.observe(*s, cfg, &everything_plays), Step::Nothing);
    }
    for _ in 1..LOADED_SAMPLES {
        s.periods += 10;
        assert_eq!(sup.observe(*s, cfg, &everything_plays), Step::Nothing);
    }
    s.periods += 10;
    sup.observe(*s, cfg, &everything_plays)
}

#[test]
fn custom_hold_requires_two_disjoint_attributed_windows() {
    use audivane_protocol::CircuitSolverRate::{Auto, Standard};
    for rate in [Standard, Auto] {
        let (cfg, mut s) = custom_fixture(rate);
        let mut sup = Supervisor::default();
        assert!(matches!(
            custom_window(&mut sup, &cfg, &mut s),
            Step::CircuitFloor { .. }
        ));
        assert!(sup.floor_report().is_some());
        assert_eq!(
            custom_window(&mut sup, &cfg, &mut s),
            Step::HoldCustom { token: 42 }
        );
        assert!(sup.floor_report().is_none());
        assert!(sup.report().is_none());
    }
}

#[test]
fn custom_warning_resets_on_calm_stop_stale_timing_or_replacement() {
    for change in 0..6 {
        let (cfg, mut s) = custom_fixture(audivane_protocol::CircuitSolverRate::Standard);
        let mut sup = Supervisor::default();
        assert!(matches!(
            custom_window(&mut sup, &cfg, &mut s),
            Step::CircuitFloor { .. }
        ));
        let mut interrupted = s;
        match change {
            0 => interrupted.load = 0.1,
            1 => interrupted.running = false,
            2 => interrupted.stage_load = None,
            3 => interrupted.custom_hold_token += 1,
            4 => interrupted.device += 1,
            _ => interrupted.chain_swap_seq += 1,
        }
        for _ in 0..if change == 0 { sample::WINDOW } else { 1 } {
            interrupted.periods += 10;
            assert_eq!(
                sup.observe(interrupted, &cfg, &everything_plays),
                Step::Nothing
            );
        }
        assert!(sup.floor_report().is_none());
    }
}

#[test]
fn custom_spike_or_unattributed_load_cannot_hold() {
    let (cfg, mut s) = custom_fixture(audivane_protocol::CircuitSolverRate::Standard);
    let mut sup = Supervisor::default();
    assert_eq!(sup.observe(s, &cfg, &everything_plays), Step::Nothing);
    s.load = 0.1;
    for _ in 0..sample::WINDOW {
        s.periods += 10;
        assert_eq!(sup.observe(s, &cfg, &everything_plays), Step::Nothing);
    }
    assert!(sup.floor_report().is_none());
    s.load = 1.1;
    s.stage_load = None;
    assert!(matches!(
        custom_window(&mut sup, &cfg, &mut s),
        Step::Try(_)
    ));
}

#[test]
fn custom_hold_needs_fresh_dominant_work_and_never_bypasses_while_held() {
    let (cfg, mut s) = custom_fixture(audivane_protocol::CircuitSolverRate::Standard);
    let mut sup = Supervisor::default();
    assert!(matches!(
        custom_window(&mut sup, &cfg, &mut s),
        Step::CircuitFloor { .. }
    ));
    for _ in 0..2 * sample::WINDOW {
        assert_eq!(sup.observe(s, &cfg, &everything_plays), Step::Nothing);
    }
    assert!(sup.floor_report().is_none());
    s.stage_load.as_mut().unwrap().circuit = 0.12;
    assert!(matches!(
        custom_window(&mut sup, &cfg, &mut s),
        Step::Try(_)
    ));
    let mut sup = Supervisor::default();
    s.custom_hold_token = crate::api::CUSTOM_HELD;
    for _ in 0..3 * sample::WINDOW {
        s.periods += 10;
        s.xrun_events += 3;
        assert_eq!(sup.observe(s, &cfg, &everything_plays), Step::Nothing);
    }
}

fn replan_request() -> EngineConfig {
    let mut config = EngineConfig {
        device: "hw:CARD=USB,DEV=0".into(),
        ..EngineConfig::default()
    };
    config.chain.upsampler.target = RateTarget::Ratio(32);
    config
}

fn replan_off_confirmed(cfg: &EngineConfig) -> (Supervisor, Sample) {
    let mut supervisor = Supervisor::default();
    supervisor.seed(cfg, 1);
    let mut sample = Sample {
        running: true,
        device: 1,
        load: 1.4,
        output_rate: 768_000,
        ratio: RateRatio::integer(16),
        chain_generation: 1,
        ..Sample::default()
    };
    for _ in 0..40 {
        if let Step::Try(t) = supervisor.observe(sample, cfg, &everything_plays) {
            assert_eq!(
                supervisor.config_for(&t, cfg).chain.upsampler.target,
                RateTarget::Off
            );
            supervisor.commit(t, cfg, 2);
            sample.chain_generation = 2;
            sample.load = 0.25;
            assert_eq!(
                supervisor.observe(sample, cfg, &everything_plays),
                Step::Confirmed
            );
            return (supervisor, sample);
        }
    }
    panic!("failed to establish a confirmed fallback");
}

#[test]
fn confirmed_fallback_times_out_if_format_reopen_hangs() {
    let mut cfg = replan_request();
    let (mut sup, mut s) = replan_off_confirmed(&cfg);
    cfg.formats.reverse();
    sup.commit_request(&cfg, 3);
    s.running = false;
    s.switching = true;
    s.wanted = true;
    let advanced =
        (0..110).any(|_| matches!(sup.observe(s, &cfg, &everything_plays), Step::Try(_)));
    assert!(
        advanced,
        "confirmed fallback never times out when its reopen stalls"
    );
}

#[test]
fn changing_master_period_count_ends_same_rate_fallback() {
    let cfg = circuit_auto("line_stage");
    let level = ladder::Level::SameRate {
        solver_hz: Some(96_000),
        lighter_up: None,
        landing: (48_000, 192_000),
    };
    assert!(!ladder::ends(&level, &cfg, &cfg));
    let mut edited = cfg.clone();
    edited.alsa_periods = 2;
    assert!(ladder::ends(&level, &cfg, &edited));
}

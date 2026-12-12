//! Live edits, publication order, and the resume gate.

use super::harness::{BuilderProcHarness, eq_profile, test_cfg, tone_peak_44k};
use crate::engine::*;
use audivane_protocol::ipc::{AbConfig, LevelMatch};

#[test]
fn a_newer_swap_never_strands_a_resume() {
    // A reopen at 160/147 gates its resume on the chain it negotiated;
    // edits land before the RT thread takes it (latest wins). The
    // resume completes on the newest chain. (A switch to Direct in
    // between is the RT thread's: it reopens when the DSP sink's chain
    // would not fit.)
    let cross = RateRatio::new(160, 147);
    let mut cfg = test_cfg();
    cfg.chain.upsampler = audivane_dsp_core::upsampling::resample::ManualConfig {
        target: RateTarget::MaxRateAny(48_000),
        preset: Some(audivane_protocol::FilterPreset::GaussianLong),
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    cfg.chain.eq = Some(eq_profile(0.0, 0.0));
    let mut h = BuilderProcHarness::new(cfg.clone());
    let chain = h.negotiate(44_100, cross, SinkChoice::Dsp, SampleFormat::S32);
    let gate = chain.required_chain_seq.expect("gated");
    let mut edited = cfg.clone();
    for gain in [-3.0, -6.0, -12.0] {
        edited.chain.eq = Some(eq_profile(0.0, gain));
        h.state
            .apply_config(
                &edited,
                &h.mirror,
                EngineState::Switching,
                44_100,
                Some(SinkChoice::Dsp),
                None,
            )
            .unwrap();
    }
    let (db, silent) = tone_peak_44k(&mut h, SinkChoice::Dsp, cross);
    assert!(
        audivane_io_core::driver::EngineAudioProcessor::is_chain_ready(
            &h.proc,
            SinkChoice::Dsp,
            cross,
            Some(gate)
        )
    );
    assert!(!silent);
    assert!((db + 18.0).abs() < 0.5, "{db:.2} dBFS");
}

#[test]
fn the_config_s_followers_run_and_an_outputs_edit_leaves_the_master_alone() {
    use audivane_protocol::ipc::{FollowerConfig, FollowerState as W};
    let (a, b) = ("hw:CARD=NoSuchA,DEV=0", "hw:CARD=NoSuchB,DEV=0");
    let cfg = test_cfg();
    let mut h = BuilderProcHarness::new(cfg.clone());
    h.negotiate(48_000, RateRatio::ONE, SinkChoice::Dsp, SampleFormat::S32);
    let swap_seq = h.state.publication.last_swap_seq();
    let mut with = cfg.clone();
    with.outputs.followers = vec![
        FollowerConfig::new(a),
        FollowerConfig {
            enabled: false,
            trim_ms: 1.5,
            volume_db: -6.0,
            ..FollowerConfig::new(b)
        },
    ];
    let apply = |h: &mut BuilderProcHarness, c: &EngineConfig| {
        h.state
            .apply_config(
                c,
                &h.mirror,
                EngineState::Playing,
                48_000,
                Some(SinkChoice::Dsp),
                None,
            )
            .unwrap()
    };
    assert!(!apply(&mut h, &with), "an outputs edit reopens nothing");
    assert_eq!(
        h.state.publication.last_swap_seq(),
        swap_seq,
        "nor rebuilds the master"
    );
    assert!(h.state.followers.contains(a) && h.state.followers.contains(b));
    let c = h.state.followers.controls(b).unwrap();
    assert_eq!(
        (c.trim_ms(), c.volume_db(), c.enabled()),
        (1.5, -6.0, false)
    );
    let st = h.state.outputs_status();
    assert_eq!(st.followers.len(), 2);
    assert_eq!(st.followers[0].device, a);
    assert_eq!(st.followers[1].trim_ms, 1.5);
    assert!(st.followers.iter().all(|f| f.state != W::Locked));

    // An edit sets the controls; a follower playing late cannot play
    // earlier, so a trim 3.5 ms earlier goes into its lateness.
    c.set_lag_ms(4.0);
    let mut edited = with.clone();
    edited.outputs.followers[1].enabled = true;
    edited.outputs.followers[1].trim_ms = -2.0;
    apply(&mut h, &edited);
    let c = h.state.followers.controls(b).unwrap();
    assert_eq!((c.trim_ms(), c.lag_ms(), c.enabled()), (-2.0, 7.5, true));
    // A later trim takes the lateness back first: 3 ms later, 4.5 ms
    // late; 10 ms later still, aligned again (the rest moves it).
    let mut later = edited.clone();
    later.outputs.followers[1].trim_ms = 1.0;
    apply(&mut h, &later);
    let c = h.state.followers.controls(b).unwrap();
    assert_eq!((c.trim_ms(), c.lag_ms()), (1.0, 4.5));
    later.outputs.followers[1].trim_ms = 11.0;
    apply(&mut h, &later);
    let c = h.state.followers.controls(b).unwrap();
    assert_eq!((c.trim_ms(), c.lag_ms()), (11.0, 0.0));
    let edited = later;

    // Removed from the list: stopped; none left: no alignment.
    let mut one = edited.clone();
    one.outputs.followers.remove(0);
    apply(&mut h, &one);
    assert!(!h.state.followers.contains(a) && h.state.tee.slots().get(a).is_none());
    h.state.align.ms = 7.0;
    apply(&mut h, &cfg);
    assert!(h.state.followers.is_empty());
    assert_eq!(h.state.align.ms, 0.0);
    assert_eq!(h.state.outputs_status(), OutputsStatus::default());
    assert_eq!(h.state.publication.last_swap_seq(), swap_seq);
}

#[test]
fn parked_filter_files_are_checked_on_return_even_when_muted() {
    use audivane_protocol::ipc::FollowerConfig;
    let mut cfg = test_cfg();
    let device = "hw:CARD=NoSuchA,DEV=0";
    cfg.outputs.followers.push(FollowerConfig {
        enabled: false,
        chain_patch: Some(serde_json::json!({
            "convolution": [{"ir_path": "missing-parked-follower-ir.wav"}]
        })),
        ..FollowerConfig::new(device)
    });
    cfg.outputs.max_followers = 0;
    let mut cache = IrCache::new();
    validate_engine_config(&cfg, &mut cache, 48_000).unwrap();
    cfg.outputs.max_followers = 1;
    let err = validate_engine_config(&cfg, &mut cache, 48_000).unwrap_err();
    assert!(err.message.contains(device), "{err}");
}

#[test]
fn unused_capacity_keeps_live_controls_and_the_master_untouched() {
    use audivane_protocol::ipc::FollowerConfig;
    let mut cfg = test_cfg();
    let device = "hw:CARD=NoSuchA,DEV=0";
    cfg.outputs.followers.push(FollowerConfig::new(device));
    let mut h = BuilderProcHarness::new(cfg.clone());
    h.negotiate(48_000, RateRatio::ONE, SinkChoice::Dsp, SampleFormat::S32);
    h.state.followers.insert_idle(device, &cfg, None);
    h.state
        .followers
        .controls(device)
        .unwrap()
        .set_enabled(false);
    let swap = h.state.publication.last_swap_seq();
    cfg.outputs.max_followers = u32::MAX;
    assert!(h.state.apply_unused_follower_limit(&cfg, &h.mirror));
    assert_eq!(h.state.cfg, cfg);
    assert!(!h.state.followers.controls(device).unwrap().enabled());
    assert_eq!(h.state.publication.last_swap_seq(), swap);
    cfg.outputs.max_followers = 0;
    assert!(!h.state.apply_unused_follower_limit(&cfg, &h.mirror));
    cfg.outputs.max_followers = 1;
    cfg.outputs.followers[0].trim_ms = 1.0;
    assert!(!h.state.apply_unused_follower_limit(&cfg, &h.mirror));
}

#[test]
fn apply_config_varispeed_only_change_skips_chain_rebuild_and_checks_budget() {
    let r = RateRatio::new(147, 160);
    let mut cfg = test_cfg();
    cfg.chain.upsampler = audivane_dsp_core::upsampling::resample::ManualConfig {
        target: RateTarget::Rate(705_600),
        taps: 64,
        taps_unit: audivane_protocol::TapsUnit::Input,
        cutoff: 0.95,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    let mut h = BuilderProcHarness::new(cfg.clone());
    h.negotiate(768_000, r, SinkChoice::Dsp, SampleFormat::S32);
    let swap_seq_before = h.state.publication.last_swap_seq();

    // Enabling varispeed at 768 -> 705.6 kHz with 64 taps breaks the
    // static budget and is refused without committing anything.
    let mut over = cfg.clone();
    over.varispeed.enabled = true;
    over.varispeed.speed = 1.05;
    let err = h
        .state
        .apply_config(
            &over,
            &h.mirror,
            EngineState::Playing,
            768_000,
            Some(SinkChoice::Dsp),
            None,
        )
        .unwrap_err();
    assert!(err.message.contains("varispeed at 768000 Hz"), "{err}");
    assert!(!h.state.cfg.varispeed.enabled);
    assert_eq!(h.state.varispeed_requests, 0);
    assert_eq!(h.state.publication.last_swap_seq(), swap_seq_before);

    // At 48 kHz x1, enabling varispeed via set_config skips the chain
    // rebuild and bumps varispeed_requests.
    let cfg48 = test_cfg();
    let mut h48 = BuilderProcHarness::new(cfg48.clone());
    h48.negotiate(48_000, RateRatio::ONE, SinkChoice::Dsp, SampleFormat::S32);
    let seq48 = h48.state.publication.last_swap_seq();
    let mut vs_on = cfg48;
    vs_on.varispeed.enabled = true;
    vs_on.varispeed.speed = 1.1;
    let reopen = h48
        .state
        .apply_config(
            &vs_on,
            &h48.mirror,
            EngineState::Playing,
            48_000,
            Some(SinkChoice::Dsp),
            None,
        )
        .unwrap();
    assert!(!reopen);
    assert_eq!(
        h48.state.publication.last_swap_seq(),
        seq48,
        "varispeed-only edit must not rebuild the chain"
    );
    assert!(h48.state.varispeed.requested());
    assert_eq!(h48.state.varispeed_speed, 1.1);
    assert_eq!(h48.state.varispeed_requests, 1);
}

#[test]
fn rejected_live_varispeed_request_never_retires_accepted_stage() {
    use audivane_io_core::driver::EngineAudioProcessor;
    let r = RateRatio::new(147, 160);
    let mut cfg = test_cfg();
    cfg.chain.upsampler = audivane_dsp_core::upsampling::resample::ManualConfig {
        target: RateTarget::Rate(705_600),
        taps: 16,
        taps_unit: audivane_protocol::TapsUnit::Input,
        cutoff: 0.95,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    let mut h = BuilderProcHarness::with_varispeed(cfg.clone(), 8);
    h.negotiate(768_000, r, SinkChoice::Dsp, SampleFormat::S32);

    // Enable varispeed on the accepted 16-tap chain and install it on RT.
    h.state
        .set_varispeed(true, 1.05, 200.0, &h.mirror, None)
        .unwrap();
    h.proc.poll_updates(SinkChoice::Dsp, 768_000, r, false);
    assert_eq!(h.state.varispeed.built_rate(), Some(768_000));
    assert!(h.varispeed_applied.snapshot().enabled);

    // An expensive 80-tap outgoing chain is still in flight while the live
    // config is 16 taps: a live set_varispeed(true, ...) fails the budget and
    // leaves the accepted stage and its state alone.
    let mut heavy = cfg;
    heavy.chain.upsampler = audivane_dsp_core::upsampling::resample::ManualConfig {
        target: RateTarget::Rate(705_600),
        taps: 80,
        taps_unit: audivane_protocol::TapsUnit::Input,
        cutoff: 0.95,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    h.state.publication.record_in_flight(99, heavy);
    let err = h
        .state
        .set_varispeed(true, 1.15, 200.0, &h.mirror, None)
        .unwrap_err();
    assert_eq!(err.code, RpcError::INVALID_PARAMS);
    assert!(err.message.contains("varispeed at 768000 Hz"), "{err}");
    assert_eq!(h.state.varispeed.built_rate(), Some(768_000));
    assert!(h.state.varispeed.requested());
    assert_eq!(h.state.varispeed.last_error, None);
    assert_eq!(h.state.cfg.varispeed.speed, 1.05);
    assert_eq!(h.mirror.varispeed_request(), (true, 1.05));
    // RT never received a Disable command.
    h.proc.poll_updates(SinkChoice::Dsp, 768_000, r, false);
    assert!(h.varispeed_applied.snapshot().enabled);
}

#[test]
fn an_edit_never_discards_the_chain_a_reopen_waits_for() {
    // 48 kHz x1 with a 48 kHz target; the swap queue is full of edits.
    // The graph moves to 44.1 kHz: the negotiated 160/147 chain is
    // deferred, and an EQ edit lands before it is published. The edit
    // must build for 44.1 kHz at 160/147 too, so the resume completes.
    let cross = RateRatio::new(160, 147);
    let mut cfg = test_cfg();
    cfg.chain.upsampler = audivane_dsp_core::upsampling::resample::ManualConfig {
        target: RateTarget::Rate(48_000),
        preset: Some(audivane_protocol::FilterPreset::GaussianLong),
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    let mut h = BuilderProcHarness::new(cfg.clone());
    h.negotiate(48_000, RateRatio::ONE, SinkChoice::Dsp, SampleFormat::S32);
    h.proc.set_swap_drain_paused(true);
    let mut i = 0;
    while !h.state.publication.has_deferred_swap() {
        i += 1;
        let mut filler = cfg.clone();
        filler.chain.eq = Some(eq_profile(-(f64::from(i)) * 0.1, 0.0));
        h.state
            .apply_config(
                &filler,
                &h.mirror,
                EngineState::Playing,
                48_000,
                Some(SinkChoice::Dsp),
                None,
            )
            .unwrap();
        cfg = filler;
    }
    let gate = h
        .state
        .apply_negotiated(
            44_100,
            cross,
            SinkChoice::Dsp,
            SampleFormat::S32,
            &h.mirror,
            &h.ab_atomic,
            None,
        )
        .required_chain_seq
        .expect("gated");
    assert!(h.state.publication.has_deferred_swap());
    let mut edited = cfg.clone();
    edited.chain.eq = Some(eq_profile(0.0, -6.0));
    h.state
        .apply_config(
            &edited,
            &h.mirror,
            EngineState::Switching,
            44_100,
            Some(SinkChoice::Dsp),
            None,
        )
        .unwrap();
    h.proc.set_swap_drain_paused(false);
    for _ in 0..8 {
        audivane_io_core::driver::EngineAudioProcessor::poll_updates(
            &mut h.proc,
            SinkChoice::Dsp,
            44_100,
            cross,
            false,
        );
        while h.recycle_rx.pop().is_ok() {}
        h.state.flush_pending_swap(&h.mirror, None);
    }
    assert!(!h.state.publication.has_deferred_swap());
    assert!(
        audivane_io_core::driver::EngineAudioProcessor::is_chain_ready(
            &h.proc,
            SinkChoice::Dsp,
            cross,
            Some(gate)
        ),
        "the resume waits for a 160/147 chain nobody publishes"
    );
    let (db, silent) = tone_peak_44k(&mut h, SinkChoice::Dsp, cross);
    assert!(!silent && (db + 12.0).abs() < 0.5, "{db:.2} dBFS");
}

#[test]
fn circuit_load_edit_reaches_the_running_processor() {
    use audivane_dsp_core::harmonics::{ReadoutSweeps, wiring_readout};
    use audivane_io_core::driver::EngineAudioProcessor;
    use audivane_protocol::{LoadRef, harmonics_system};
    use std::f64::consts::TAU;

    const RATE: u32 = 48_000;
    const FREQ: f64 = 10_000.0;
    const LEVEL: f64 = -12.0;
    const BLOCK: usize = 480;
    let sample_rate = f64::from(RATE);
    let ratio = RateRatio::ONE;
    let sink = SinkChoice::Dsp;
    let mut cfg = test_cfg();
    let mut harmonics = harmonics_system("set_amp").unwrap().to_config();
    harmonics.enabled = true;
    crate::harmonics_test_wiring::set_circuit(&mut harmonics, true);
    // Use a higher resistance so this tone separates the two loads by
    // comfortably more than the readout comparison tolerance.
    crate::harmonics_test_wiring::load(&mut harmonics).impedance = LoadRef::Resistor { ohm: 16.0 };
    // The amp at the drive this check was tuned at (a 1.75 V source at
    // full scale): the knob takes the system's hotter Source back down.
    cfg.volume.volume_db = 20.0 * (1.75 / harmonics.devices[0].outputs[0].nominal_peak_v).log10();
    cfg.chain.harmonics = Some(harmonics);
    let mut h = BuilderProcHarness::new(cfg.clone());
    let n = h.negotiate(RATE, ratio, sink, SampleFormat::S32);
    assert!(n.error.is_none(), "{n:?}");

    let amp = 10f64.powf(LEVEL / 20.0);
    let phase = |i: usize| TAU * FREQ * i as f64 / sample_rate;
    let input: [f32; 2 * BLOCK] = std::array::from_fn(|i| (amp * phase(i / 2).sin()) as f32);
    let mut out = [0; 2 * BLOCK];
    let mut pos = 0;
    // The 480-frame block holds exactly 100 cycles at 10 kHz. Stop
    // after installation once consecutive coherent gains agree.
    let mut gain = |h: &mut BuilderProcHarness| {
        let mut previous = f64::NAN;
        for block in 0..80 {
            h.proc.poll_updates(sink, RATE, ratio, true);
            h.proc
                .process_block(sink, &input, &input, &mut out, 2, ratio, RATE, pos);
            pos += BLOCK as u64;
            if block < 20 {
                continue;
            }
            let (s, c) = out
                .iter()
                .step_by(2)
                .enumerate()
                .fold((0.0, 0.0), |(s, c), (i, &v)| {
                    let x = f64::from(v) / 2_147_483_648.0;
                    (s + x * phase(i).sin(), c + x * phase(i).cos())
                });
            let level = 20.0 * (2.0 * s.hypot(c) / (BLOCK as f64 * amp)).log10();
            if h.proc.active_generation() == h.state.publication.config_generation()
                && (level - previous).abs() < 0.003
            {
                return level;
            }
            previous = level;
        }
        panic!("loaded circuit did not settle: last coherent gain {previous:.3} dB");
    };
    // At the master volume, as `harmonics_readout` takes it.
    let readout = |h: &BuilderProcHarness| {
        wiring_readout(
            &audivane_dsp_core::harmonics::at_wiring_volume(
                h.state.cfg.chain.harmonics.as_ref().unwrap(),
                crate::engine::volume::target_db(&h.state.cfg.volume),
            ),
            sample_rate,
            Some(ReadoutSweeps {
                level_sweep_hz: Some(1000.0),
                freq_sweep_dbfs: Some(LEVEL),
            }),
        )
        .unwrap()
    };
    let response_gain = |r: &audivane_protocol::ipc::HarmonicsReadout| {
        r.freq_sweep
            .iter()
            .find(|p| p.freq_hz == FREQ)
            .unwrap()
            .gain_db
    };

    let resistor_gain = gain(&mut h);
    let resistor = readout(&h);
    assert_eq!(resistor.circuit_load.as_deref(), Some("16 Ω resistor"));

    crate::harmonics_test_wiring::load(cfg.chain.harmonics.as_mut().unwrap()).impedance =
        LoadRef::Archetype {
            id: "ported_2way_8".into(),
        };
    h.state
        .apply_config(
            &cfg,
            &h.mirror,
            EngineState::Playing,
            RATE,
            Some(sink),
            None,
        )
        .unwrap();
    assert_eq!(h.state.cfg.chain.harmonics, cfg.chain.harmonics);
    let speaker_gain = gain(&mut h);
    assert_eq!(
        h.proc.active_generation(),
        h.state.publication.config_generation()
    );
    let speaker = readout(&h);
    assert_ne!(speaker.circuit_load, resistor.circuit_load);
    let rendered = speaker_gain - resistor_gain;
    let measured = response_gain(&speaker) - response_gain(&resistor);
    assert!(rendered < -0.3, "rendered change {rendered:.3} dB");
    assert!(
        (rendered - measured).abs() < 0.05,
        "rendered {rendered:.3} dB, readout {measured:.3} dB"
    );
}

#[test]
fn rejected_solver_rate_keeps_the_running_circuit() {
    use audivane_protocol::{CircuitSolverRate, harmonics_system};

    let rate = 48_000;
    let sink = SinkChoice::Dsp;
    let mut cfg = test_cfg();
    let mut harmonics = harmonics_system("tube_otl_headphone").unwrap().to_config();
    harmonics.enabled = true;
    crate::harmonics_test_wiring::set_circuit(&mut harmonics, true);
    cfg.chain.harmonics = Some(harmonics);
    let mut h = BuilderProcHarness::new(cfg.clone());
    let negotiated = h.negotiate(rate, RateRatio::ONE, sink, SampleFormat::S32);
    assert!(negotiated.error.is_none(), "{negotiated:?}");
    let generation = h.state.publication.config_generation();

    cfg.chain
        .harmonics
        .as_mut()
        .unwrap()
        .active_circuits_mut()
        .next()
        .unwrap()
        .solver_rate = CircuitSolverRate::Highest;
    let quantum = cfg.quantum;
    for q in [quantum, quantum * 2] {
        cfg.quantum = q;
        let result = h.state.apply_config(
            &cfg,
            &h.mirror,
            EngineState::Playing,
            rate,
            Some(sink),
            None,
        );
        let error = result.expect_err("the stock OTL load fails its fit at 768 kHz");
        assert!(error.message.contains("768000 Hz solver"), "{error:?}");
        assert_eq!(h.state.publication.config_generation(), generation);
        assert_eq!(h.state.cfg.quantum, quantum);
        let old = h.state.cfg.chain.harmonics.as_ref().unwrap();
        assert_eq!(
            old.active_circuit().unwrap().solver_rate,
            CircuitSolverRate::Standard
        );
    }
}

#[test]
fn a_slow_floor_circuit_refuses_only_the_edit_that_brings_it_in() {
    use audivane_protocol::ipc::OverloadAction;

    const RATE: u32 = 48_000;
    let sink = SinkChoice::Dsp;
    let mut harmonics = audivane_protocol::harmonics_system("class_ab_ss_amp")
        .unwrap()
        .to_config();
    harmonics.enabled = true;
    // Timed at 140 % of real time (debug builds never time).
    floor::seed_timing(&harmonics, RATE, 1.4);
    let mut slow = test_cfg();
    slow.chain.harmonics = Some(harmonics);
    let apply = |h: &mut BuilderProcHarness, cfg: &EngineConfig, kind| {
        h.state.apply_config_at_landing(
            cfg,
            &h.mirror,
            EngineState::Playing,
            RATE,
            Some(sink),
            None,
            None,
            kind,
        )
    };

    // A saved pair whose chain A is too slow lands (a restart): it plays
    // and status warns, without waiting for a timing.
    let mut pair = slow.clone();
    // Level matching off: its analytic offset renders the circuit, seconds
    // of work that has nothing to do with the floor.
    pair.ab = Some(AbConfig {
        level: LevelMatch::Off,
        ..AbConfig::chain(slow.chain.clone())
    });
    let mut h = BuilderProcHarness::new(pair.clone());
    let n = h.negotiate(RATE, RateRatio::ONE, sink, SampleFormat::S32);
    assert!(n.error.is_none(), "{n:?}");
    let report = h.mirror.circuit_floor.report().expect("the landing warns");
    assert_eq!(report.action, OverloadAction::CircuitFloor);
    assert!(
        report.message.contains("nothing was switched"),
        "{report:?}"
    );

    // The overload supervisor turns A/B off: an internal rebuild, never
    // refused for the timing, and the warning stays.
    apply(&mut h, &slow, ApplyKind::Internal).expect("A/B off is not refused");
    assert_eq!(h.state.cfg, slow);
    assert!(h.mirror.circuit_floor.report().is_some());

    // An edit that leaves the circuit as it plays is not refused either.
    let mut eq = slow.clone();
    eq.chain.eq = Some(eq_profile(-3.0, 2.0));
    apply(&mut h, &eq, ApplyKind::Edit).expect("an EQ edit is not refused");
    assert!(h.mirror.circuit_floor.report().is_some());

    // Back to a neutral chain: the warning ends. An edit that brings the
    // circuit in is refused, and the Approximation is the way out at the
    // floor tier.
    apply(&mut h, &test_cfg(), ApplyKind::Edit).unwrap();
    assert!(h.mirror.circuit_floor.report().is_none());
    let error = apply(&mut h, &slow, ApplyKind::Edit).unwrap_err();
    assert_eq!(error.code, RpcError::INVALID_PARAMS);
    assert!(error.message.contains("Approximation"), "{error:?}");
    assert_eq!(h.state.cfg, test_cfg(), "kept the accepted config");
    assert!(h.mirror.circuit_floor.report().is_none());
    // The same config from the supervisor (its end, a rate plan) plays.
    apply(&mut h, &slow, ApplyKind::Internal).unwrap();
    assert!(h.mirror.circuit_floor.report().is_some());

    // Above the floor a lower tier is the way out, not the Approximation.
    let mut highest = slow.clone();
    let graph = highest.chain.harmonics.as_mut().unwrap();
    for circuit in graph.active_circuits_mut() {
        circuit.solver_rate = audivane_protocol::CircuitSolverRate::Highest;
    }
    floor::seed_timing(graph, RATE, 1.4);
    apply(&mut h, &test_cfg(), ApplyKind::Edit).unwrap();
    let error = apply(&mut h, &highest, ApplyKind::Edit).unwrap_err();
    assert!(
        error.message.contains("the Highest solver tier"),
        "{error:?}"
    );
    assert!(
        error.message.contains("down to Standard) or Auto"),
        "{error:?}"
    );
    assert!(!error.message.contains("Approximation"), "{error:?}");
    assert_eq!(h.state.cfg, test_cfg(), "kept the accepted config");
}

#[test]
fn select_resets_overs_only_after_reservation_and_before_publication() {
    use audivane_dsp_core::output::dither::ClipStats;

    let mut h = BuilderProcHarness::new(test_cfg());
    let (tx, mut rx) = rtrb::RingBuffer::new(1);
    h.state.cmd_tx = tx;
    let meters = MeterBank::new(2);
    let select = || RtDspCmd::AbSelect {
        side: AbSide::B,
        crossfade_ms: 0.0,
    };
    let record = |ab_overs| {
        meters.record_i32_output(
            &[0, 0],
            2,
            ClipStats {
                ab_overs,
                ..Default::default()
            },
        );
    };
    record([3.0, 0.0]);
    h.state
        .push_cmd_with(select(), None, || {
            assert!(rx.pop().is_err());
            assert_eq!(h.ab_atomic.load(Ordering::Acquire), side_to_u8(AbSide::A));
            meters.reset_ab_overs();
        })
        .unwrap();
    assert!(matches!(rx.pop(), Ok(RtDspCmd::AbSelect { .. })));
    record([0.0, 1.0]);
    assert_eq!(meters.ab_overs(), [0.0, 1.0]);

    h.state
        .push_cmd(RtDspCmd::SetDspEnabled(true), None)
        .unwrap();
    assert!(
        h.state
            .push_cmd_with(select(), None, || meters.reset_ab_overs())
            .is_err()
    );
    assert_eq!(meters.ab_overs(), [0.0, 1.0]);
}

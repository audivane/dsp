//! The builder against the real processor: chain building, negotiation,
//! varispeed and convolution guards.

use super::validation::validate_chain_params;
use super::*;
use audivane_protocol::ipc::AbConfig;
use audivane_protocol::ipc::LevelMatch;
use audivane_protocol::{Band, ConvolutionConfig, EqProfile, FilterType, UpsamplerConfig};
mod load_calibration;

pub(super) fn test_cfg() -> EngineConfig {
    EngineConfig {
        device: "hw:Loopback,0,0".into(),
        chain: ChainConfig::neutral(),
        ..Default::default()
    }
}

#[test]
fn fractional_mhz_with_ab_and_a_follower_keeps_its_landing() {
    use super::landing::open_landing;
    use crate::control::config::engine_buildable_rate_pairs;
    use audivane_protocol::MAX_OUTPUT_RATE;
    use audivane_protocol::ipc::FollowerConfig;

    let mut cfg = test_cfg();
    cfg.chain.upsampler.target = RateTarget::MaxRateAny(MAX_OUTPUT_RATE);
    cfg.ab = Some(AbConfig::chain(cfg.chain.clone()));
    let old = cfg.clone();
    cfg.outputs
        .followers
        .push(FollowerConfig::new("hw:CARD=USB,DEV=0"));

    let mask = engine_buildable_rate_pairs(&cfg);
    let mut key = probed(&dac(&[1_536_000, MAX_OUTPUT_RATE]));
    let sink = Some(SinkChoice::Dsp);
    for input in [44_100, 88_200] {
        key.graph_rate = input;
        let high = RateRatio::from_rates(input, MAX_OUTPUT_RATE);
        assert!(mask.allows_ratio(input, high));
        assert_eq!(
            open_landing(&to_driver_config(&cfg), input, Some(&key), sink),
            Some(high)
        );
        assert!(!diff_requires_reopen(
            &old,
            &cfg,
            input,
            Some(&key),
            high,
            sink
        ));
    }
}

#[test]
fn fixed_fractional_mhz_with_ab_and_a_follower_opens_the_target() {
    use audivane_io_core::driver::{DspLanding, predicted_dsp_landing};
    use audivane_protocol::MAX_OUTPUT_RATE;

    let mut cfg = test_cfg();
    cfg.rate.allowed_rates = vec![44_100, 48_000, 88_200];
    cfg.rate.default_rate = 48_000;
    cfg.chain.upsampler.target = RateTarget::Rate(MAX_OUTPUT_RATE);
    cfg.ab = Some(AbConfig::chain(cfg.chain.clone()));
    cfg.outputs
        .followers
        .push(audivane_protocol::ipc::FollowerConfig::new(
            "hw:CARD=USB,DEV=0",
        ));
    let caps = dac(&[1_536_000, MAX_OUTPUT_RATE]);
    let driver = to_driver_config(&cfg);
    for input in [44_100, 88_200] {
        assert_eq!(
            predicted_dsp_landing(&driver, Some(&caps), input).unwrap(),
            DspLanding::Opens(RateRatio::from_rates(input, MAX_OUTPUT_RATE))
        );
    }
}

#[test]
fn ab_quantum_edit_preflights_at_the_device_landing() {
    use audivane_protocol::{CircuitSolverRate, harmonics_system};

    const RATE: u32 = 48_000;
    let mut cfg = test_cfg();
    cfg.chain.upsampler.target = RateTarget::Ratio(3);
    let mut harmonics = harmonics_system("tube_output_stage").unwrap().to_config();
    harmonics.active_circuits_mut().next().unwrap().solver_rate = CircuitSolverRate::High;
    cfg.chain.harmonics = Some(harmonics);
    let mut ab = AbConfig::new(audivane_protocol::ipc::AbB::Chain(Box::new(
        cfg.chain.clone(),
    )));
    ab.chain_b = cfg.chain.clone();
    cfg.ab = Some(ab);

    let mut h = BuilderProcHarness::new(cfg.clone());
    let mut key = probed(&dac(&[RATE]));
    key.graph_rate = RATE;
    h.state.negotiated_key = Some(key);
    let negotiated = h.negotiate(RATE, RateRatio::ONE, SinkChoice::Dsp, SampleFormat::S32);
    assert!(negotiated.error.is_none(), "{negotiated:?}");
    cfg.quantum *= 2;
    let reopen = h
        .state
        .apply_config(
            &cfg,
            &h.mirror,
            EngineState::Playing,
            RATE,
            Some(SinkChoice::Dsp),
            None,
        )
        .unwrap();
    assert!(reopen);
    assert_eq!(h.state.cfg.quantum, cfg.quantum);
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
            if h.proc.active_generation() == h.state.config_generation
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
    assert_eq!(h.proc.active_generation(), h.state.config_generation);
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
    let generation = h.state.config_generation;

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
        assert_eq!(h.state.config_generation, generation);
        assert_eq!(h.state.cfg.quantum, quantum);
        let old = h.state.cfg.chain.harmonics.as_ref().unwrap();
        assert_eq!(
            old.active_circuit().unwrap().solver_rate,
            CircuitSolverRate::Standard
        );
    }
}

/// The load calibration is a live gain: the chain plays the level it had
/// (none yet, reported pending) until the measurement lands, then the
/// builder sends the processor the gain (no rebuild) and status reports it;
/// a landing that moves nothing sends nothing.
#[test]
fn a_load_calibration_landing_is_a_live_gain_not_a_rebuild() {
    use std::sync::atomic::AtomicUsize;
    const RATE: u32 = 48_000;
    let mut cfg = test_cfg();
    let mut harmonics = audivane_protocol::harmonics_system("set_amp")
        .unwrap()
        .to_config();
    harmonics.enabled = true;
    harmonics.system = Some("set_amp".into());
    crate::harmonics_test_wiring::set_circuit(&mut harmonics, false);
    cfg.chain.harmonics = Some(harmonics);
    let mut h = BuilderProcHarness::new(cfg.clone());
    h.state.load_cal = super::load_cal::LoadCalibrator::new(Arc::new(|_, _, _| Some(2.0)));
    h.state
        .load_cal
        .share_status(Arc::clone(&h.mirror.load_calibration));
    let landed = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&landed);
    h.state.load_cal.set_landed(Arc::new(move || {
        count.fetch_add(1, Ordering::SeqCst);
    }));
    let n = h.negotiate(RATE, RateRatio::ONE, SinkChoice::Dsp, SampleFormat::S32);
    assert!(n.error.is_none(), "{n:?}");
    let start = Instant::now();
    while landed.load(Ordering::SeqCst) == 0 {
        assert!(start.elapsed() < Duration::from_secs(10), "never landed");
        std::thread::sleep(Duration::from_millis(2));
    }
    let seq = h.state.next_swap_seq;
    h.state.load_calibrated(&h.mirror, None);
    assert_eq!(h.state.load_sent[0].1, Some(-2.0));
    assert_eq!(h.state.next_swap_seq, seq, "a landing rebuilt");
    assert_eq!(
        *h.mirror.load_calibration.lock().unwrap(),
        [Some((-2.0, false)), None]
    );
    h.state.load_calibrated(&h.mirror, None);
    assert_eq!(h.state.next_swap_seq, seq, "rebuilt for nothing");
}

/// A load calibration belongs to the chain built for its system, load and
/// rate (re-check 4, P1): the 600 ohm tube stage's +26.49 dB correction
/// never reaches an OTL chain, whether the OTL's own result is pending or
/// cached, and a cached tube correction never boosts the OTL chain still
/// playing while the tube chain is built. Switching tube (600 ohm) -> OTL
/// -> tube -> OTL, no sample rises above the higher of the two settled
/// levels.
#[test]
fn a_load_calibration_never_reaches_another_system() {
    use audivane_io_core::driver::EngineAudioProcessor;
    use audivane_protocol::{LoadRef, harmonics_system};
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    const RATE: u32 = 48_000;
    const BLOCK: usize = 480;
    let sink = SinkChoice::Dsp;
    let system = |id: &str| {
        let mut h = harmonics_system(id).unwrap().to_config();
        h.enabled = true;
        h.system = Some(id.into());
        h
    };
    let mut tube = test_cfg();
    let mut t = system("tube_output_stage");
    crate::harmonics_test_wiring::load(&mut t).impedance = LoadRef::Resistor { ohm: 600.0 };
    tube.chain.harmonics = Some(t);
    let mut otl = test_cfg();
    otl.chain.harmonics = Some(system("tube_otl_headphone"));

    let mut h = BuilderProcHarness::new(tube.clone());
    // The tube stage loses about 26.49 dB into 600 ohm; the OTL plays at
    // unity on its own load. A measurement waits for `release`.
    let release = Arc::new(AtomicBool::new(true));
    let r = Arc::clone(&release);
    h.state.load_cal = super::load_cal::LoadCalibrator::new(Arc::new(
        move |c: &audivane_protocol::HarmonicsConfig, _, cancel: &dyn Fn() -> bool| {
            while !r.load(Ordering::SeqCst) {
                if cancel() {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Some(if c.system.as_deref() == Some("tube_output_stage") {
                -26.49
            } else {
                0.0
            })
        },
    ));
    let landed = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&landed);
    h.state.load_cal.set_landed(Arc::new(move || {
        count.fetch_add(1, Ordering::SeqCst);
    }));
    let land = |h: &mut BuilderProcHarness, n: usize| {
        let start = Instant::now();
        while landed.load(Ordering::SeqCst) < n {
            assert!(start.elapsed() < Duration::from_secs(10), "never landed");
            std::thread::sleep(Duration::from_millis(2));
        }
        h.state.load_calibrated(&h.mirror, None);
    };
    // A quiet 1 kHz tone (-40 dBFS): a 26 dB boost shows well below the
    // limiter. Each block's peak, dBFS.
    let mut phase = 0.0_f64;
    let mut play = |h: &mut BuilderProcHarness, blocks: usize| -> Vec<f64> {
        let amp = 10f64.powf(-40.0 / 20.0);
        let step = std::f64::consts::TAU * 1000.0 / f64::from(RATE);
        let mut out = vec![0_i32; BLOCK * 2];
        (0..blocks)
            .map(|_| {
                let inp: Vec<f32> = (0..BLOCK)
                    .flat_map(|_| {
                        let s = (phase.sin() * amp) as f32;
                        phase += step;
                        [s, s]
                    })
                    .collect();
                h.proc.poll_updates(sink, RATE, RateRatio::ONE, true);
                h.proc
                    .process_block(sink, &inp, &inp, &mut out, 2, RateRatio::ONE, RATE, 0);
                while h.recycle_rx.pop().is_ok() {}
                let peak = out.iter().fold(0i64, |m, &x| m.max(i64::from(x).abs()));
                20.0 * (peak as f64 / 2_147_483_648.0).max(1e-12).log10()
            })
            .collect()
    };
    let settled = |peaks: &[f64]| {
        peaks[peaks.len() - 20..]
            .iter()
            .copied()
            .fold(f64::MIN, f64::max)
    };
    let apply = |h: &mut BuilderProcHarness, cfg: &EngineConfig| {
        h.state
            .apply_config(cfg, &h.mirror, EngineState::Playing, RATE, Some(sink), None)
            .unwrap();
    };

    let n = h.negotiate(RATE, RateRatio::ONE, sink, SampleFormat::S32);
    assert!(n.error.is_none(), "{n:?}");
    land(&mut h, 1);
    let tube_level = settled(&play(&mut h, 150));
    // OTL, its result pending: it plays without a correction, never the
    // tube's.
    release.store(false, Ordering::SeqCst);
    apply(&mut h, &otl);
    let mut heard = play(&mut h, 150);
    release.store(true, Ordering::SeqCst);
    land(&mut h, 2);
    let after = play(&mut h, 150);
    let otl_level = settled(&after);
    heard.extend(after);
    assert!(
        (tube_level - otl_level).abs() < 3.0,
        "both calibrated near unity: tube {tube_level:.2}, OTL {otl_level:.2} dBFS"
    );
    // Back to the tube (cached), then OTL (cached).
    apply(&mut h, &tube);
    heard.extend(play(&mut h, 150));
    apply(&mut h, &otl);
    heard.extend(play(&mut h, 150));
    let top = tube_level.max(otl_level);
    let loudest = heard.iter().copied().fold(f64::MIN, f64::max);
    assert!(
        loudest <= top + 0.5,
        "a block at {loudest:.2} dBFS, settled levels tube {tube_level:.2}, OTL {otl_level:.2}"
    );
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
    super::floor::seed_timing(&harmonics, RATE, 1.4);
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
    super::floor::seed_timing(graph, RATE, 1.4);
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
fn chain_params_validate_presets_and_designs() {
    let mut chain = ChainConfig {
        upsampler: audivane_dsp_core::resample::ManualConfig {
            target: RateTarget::Ratio(4),
            taps: 0,
            cutoff: 5.0,
            kaiser_beta: -1.0,
            ..Default::default()
        }
        .into_upsampler_config()
        .unwrap(),
        ..ChainConfig::neutral()
    };
    assert!(validate_chain_params(&chain).is_err());
    chain.upsampler = UpsamplerConfig {
        target: RateTarget::Ratio(4),
        preset: Some(
            audivane_protocol::FilterPreset::GaussianShort
                .name()
                .to_string(),
        ),
        ..Default::default()
    };
    assert!(validate_chain_params(&chain).is_ok());
}

#[test]
fn builds_ab_chain_with_analytic_offset_and_preserves_b_side() {
    let mut cache = IrCache::new();
    let mut cfg = test_cfg();
    cfg.chain.eq = Some(EqProfile {
        name: "flat".into(),
        preamp_db: 0.0,
        ..Default::default()
    });
    cfg.ab = Some(AbConfig {
        level: LevelMatch::default(),
        headroom: Default::default(),
        ..AbConfig::chain(ChainConfig {
            eq: Some(EqProfile {
                name: "hot".into(),
                preamp_db: 3.0,
                ..Default::default()
            }),
            ..ChainConfig::neutral()
        })
    });

    let (chain, offset_db, has_effect) =
        build_active_chain(&cfg, &mut cache, 48_000, RateRatio::integer(1), AbSide::B).unwrap();
    let offset_db = offset_db.expect("a built pair reports its gains");
    assert!(has_effect);
    assert!(
        (offset_db.offset_db + 3.0).abs() < 1e-6,
        "got {offset_db:?}"
    );
    // Never boost: B is cut, A is not; B's +3 dB preamp is matched away,
    // so the auto headroom has nothing left to cover.
    assert_eq!(offset_db.gain_a_db, 0.0);
    assert!((offset_db.gain_b_db + 3.0).abs() < 1e-6, "{offset_db:?}");
    assert!(offset_db.headroom_db.abs() < 1e-6, "{offset_db:?}");
    match chain {
        ActiveChain::Ab(ab) => assert_eq!(ab.current(), Side::B),
        _ => panic!("expected ActiveChain::Ab"),
    }
}

#[test]
fn the_rate_plan_builds_its_upsampler_at_the_rates_it_names() {
    // A request with a per-rate plan for 96 kHz: an open there builds
    // the plan's upsampler (the request stays the config), an open at
    // 48 kHz the request's; an edit after the plan moved rebuilds.
    let x2 = RateRatio::integer(2);
    let mut cfg = test_cfg();
    cfg.chain.upsampler = audivane_dsp_core::resample::ManualConfig {
        target: RateTarget::Ratio(2),
        taps: 4095,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    let light = UpsamplerConfig {
        target: cfg.chain.upsampler.target,
        ..crate::control::config::bypass_upsampler()
    };
    let mut h = BuilderProcHarness::new(cfg.clone());
    *h.state.rate_plan.lock().unwrap() = crate::api::RatePlan {
        made_for: Some((cfg.chain.upsampler.clone(), cfg.chain.output)),
        rates: vec![(96_000, light.clone())],
    };
    let n = h.negotiate(48_000, x2, SinkChoice::Dsp, SampleFormat::S32);
    assert!(n.error.is_none(), "{n:?}");
    assert_eq!(h.state.built_substitute, None);
    let n = h.negotiate(96_000, x2, SinkChoice::Dsp, SampleFormat::S32);
    assert!(n.error.is_none(), "{n:?}");
    assert_eq!(h.state.built_substitute.as_ref(), Some(&light));
    assert_eq!(h.state.cfg, cfg, "the request stays the config");
    // The plan no longer names 96 kHz: the same config rebuilds.
    *h.state.rate_plan.lock().unwrap() = crate::api::RatePlan::default();
    h.state
        .apply_config(
            &cfg,
            &h.mirror,
            EngineState::Playing,
            96_000,
            Some(SinkChoice::Dsp),
            None,
        )
        .unwrap();
    assert_eq!(h.state.built_substitute, None);
}

pub(super) struct BuilderProcHarness {
    pub(super) state: BuilderState,
    pub(super) mirror: SharedMirror,
    pub(super) ab_atomic: Arc<AtomicU8>,
    pub(super) proc: DaemonProcessor,
    pub(super) recycle_rx: rtrb::Consumer<ActiveChain>,
    #[allow(dead_code)] // held so the other end stays connected
    pub(super) gen_handle: Arc<AtomicU64>,
    pub(super) varispeed_applied: Arc<varispeed::VarispeedApplied>,
    pub(super) vs_recycle_rx: Option<rtrb::Consumer<Box<audivane_dsp_core::varispeed::Varispeed>>>,
}

impl BuilderProcHarness {
    /// Negotiate an open as the driver does: when the engine bypass
    /// resampler's design is still running, the driver falls back and
    /// comes back once it is done, negotiating again.
    pub(super) fn negotiate(
        &mut self,
        graph_rate: u32,
        ratio: RateRatio,
        sink: SinkChoice,
        format: SampleFormat,
    ) -> NegotiatedChain {
        let n = self.state.apply_negotiated(
            graph_rate,
            ratio,
            sink,
            format,
            &self.mirror,
            &self.ab_atomic,
            None,
        );
        if !n.bypass_pending {
            return n;
        }
        self.wait_bypass_designs();
        self.state.apply_negotiated(
            graph_rate,
            ratio,
            sink,
            format,
            &self.mirror,
            &self.ab_atomic,
            None,
        )
    }

    /// Wait for the engine bypass resampler's designs in flight, and
    /// commit what an edit waited for (the engine's designer callback
    /// does that).
    pub(super) fn wait_bypass_designs(&mut self) {
        self.state.designer.wait_idle();
        self.state.commit_designed(&self.mirror, None);
    }

    pub(super) fn new(init_cfg: EngineConfig) -> Self {
        let (cmd_tx, cmd_rx) = rtrb::RingBuffer::new(32);
        let (swap_tx, swap_rx) = rtrb::RingBuffer::new(32);
        let (recycle_tx, recycle_rx) = rtrb::RingBuffer::new(32);
        let mirror = SharedMirror::new(&init_cfg);
        let ab_atomic = Arc::new(AtomicU8::new(0));
        let meters = MeterBank::new(2);
        let proc = DaemonProcessor::new(
            ActiveChain::Bypass,
            init_cfg.dsp_enabled,
            2,
            1024,
            16,
            48_000,
            Arc::clone(&ab_atomic),
            meters,
            cmd_rx,
            swap_rx,
            recycle_tx,
        )
        .with_requested_swap_seq(Arc::clone(&mirror.requested_swap_seq))
        .with_initial_volume(initial_volume_target(&init_cfg));
        let shared_volume = proc.volume_handle();
        let gen_handle = proc.active_generation_handle();
        let swap_state = proc.swap_state_handle();
        let varispeed_applied = proc.varispeed_applied();
        let initial_software_db = initial_volume_target(&init_cfg).volume_db;
        let rate_plan = Arc::new(Mutex::new(crate::api::RatePlan::default()));
        let state = BuilderState {
            cfg: init_cfg,
            ir_cache: IrCache::new(),
            built_convolution: None,
            ab_side: AbSide::A,
            ab_gains: None,
            last_rate: 48_000,
            last_ratio: RateRatio::ONE,
            last_dsp_ratio: RateRatio::ONE,
            last_built_resample: false,
            out_format: None,
            negotiated_key: None,
            config_generation: 0,
            built_generation: 0,
            next_swap_seq: 0,
            swap_state,
            in_flight_cfgs: Vec::new(),
            varispeed_applied: Arc::clone(&varispeed_applied),
            pending_publication: None,
            has_pending_swap: Arc::new(AtomicBool::new(false)),
            shared_volume,
            hardware_switch: Arc::new(|_: &str| None),
            hardware_muted: false,
            amp_clip: super::amp_clip::AmpClipProber::new(Arc::clone(&mirror.amp_clips)),
            // No measurements.
            load_cal: super::load_cal::LoadCalibrator::new(Arc::new(|_, _, _| None)),
            load_requested: [None; 2],
            load_sent: [(0, None); 2],
            software_db: initial_software_db,
            dac_bits: proc.dac_bits_handle(),
            clock: Arc::new(Instant::now),
            sink_port: None,
            cmd_tx,
            swap_tx,
            designer: bypass_design::BypassDesigner::new(bypass_chain_builder()),
            pending_resample: None,
            designing: None,
            bypass_notify: None,
            negotiation_seq: 0,
            design_epoch: 0,
            design_requests: Vec::new(),
            varispeed: varispeed::VarispeedHost::detached(),
            varispeed_speed: 1.0,
            varispeed_requests: 0,
            varispeed_hold: Default::default(),
            varispeed_hold_seq: 0,
            tee: tee::TeeHost::detached(),
            followers: follower_host(Arc::clone(&rate_plan)),
            align: follower::AlignControl::default(),
            comp: follower::CompControl::default(),
            align_t0: Instant::now(),
            rate_plan,
            built_substitute: None,
        };
        Self {
            state,
            mirror,
            ab_atomic,
            proc,
            recycle_rx,
            gen_handle,
            varispeed_applied,
            vs_recycle_rx: None,
        }
    }

    /// Harness with a real `VarispeedHost` / `VarispeedRt` pair connected
    /// through a command ring of `queue_cap` slots.
    pub(super) fn with_varispeed(init_cfg: EngineConfig, queue_cap: usize) -> Self {
        let mut h = Self::new(init_cfg);
        let (vs_tx, vs_rx) = rtrb::RingBuffer::new(queue_cap);
        let (vs_recycle_tx, vs_recycle_rx) = rtrb::RingBuffer::new(16);
        h.proc = h
            .proc
            .with_varispeed(vs_rx, vs_recycle_tx, DEFAULT_CHANNELS);
        h.varispeed_applied = h.proc.varispeed_applied();
        h.state.varispeed_applied = Arc::clone(&h.varispeed_applied);
        h.state.varispeed = varispeed::VarispeedHost::new(vs_tx, DEFAULT_CHANNELS);
        h.vs_recycle_rx = Some(vs_recycle_rx);
        h
    }

    pub(super) fn measure_1khz_peak_db(&mut self, ratio: u32) -> f64 {
        use std::f64::consts::PI;
        let block_in = 1024usize;
        let amp = 10.0_f64.powf(-6.0 / 20.0);
        let step = 2.0 * PI * 1000.0 / 48_000.0;
        let mut phase = 0.0_f64;
        let mut out = vec![0_i32; block_in * (ratio as usize) * 2];
        let mut last_peak = 0.0_f64;
        for b in 0..40 {
            let mut inp = Vec::with_capacity(block_in * 2);
            for _ in 0..block_in {
                let s = (phase.sin() * amp) as f32;
                inp.push(s);
                inp.push(s);
                phase += step;
            }
            audivane_io_core::driver::EngineAudioProcessor::poll_updates(
                &mut self.proc,
                SinkChoice::Dsp,
                48_000,
                RateRatio::integer(ratio),
                true,
            );
            audivane_io_core::driver::EngineAudioProcessor::process_block(
                &mut self.proc,
                SinkChoice::Dsp,
                &inp,
                &inp,
                &mut out,
                2,
                RateRatio::integer(ratio),
                48_000,
                0,
            );
            if b == 39 {
                for &s in out.iter().step_by(2) {
                    last_peak = last_peak.max((s as f64).abs() / 2_147_483_648.0);
                }
            }
        }
        while self.recycle_rx.pop().is_ok() {}
        20.0 * last_peak.log10()
    }
}

pub(super) fn eq_profile(preamp_db: f64, gain_db: f64) -> EqProfile {
    EqProfile {
        name: "test".into(),
        preamp_db,
        bands: vec![Band {
            kind: FilterType::Peaking,
            freq_hz: 1000.0,
            gain_db,
            q: 2.0,
            enabled: true,
        }],
        ..Default::default()
    }
}

/// Run a quiet 1 kHz tone through the published chain and return the output.
fn render_quiet_tone(h: &mut BuilderProcHarness) -> Vec<i32> {
    let block_in = 1024usize;
    let amp = 10.0_f64.powf(-70.0 / 20.0);
    let step = 2.0 * std::f64::consts::PI * 1000.0 / 48_000.0;
    let mut phase = 0.0_f64;
    let mut all = Vec::new();
    let mut out = vec![0_i32; block_in * 2];
    for _ in 0..8 {
        let mut inp = Vec::with_capacity(block_in * 2);
        for _ in 0..block_in {
            let s = (phase.sin() * amp) as f32;
            inp.push(s);
            inp.push(s);
            phase += step;
        }
        audivane_io_core::driver::EngineAudioProcessor::poll_updates(
            &mut h.proc,
            SinkChoice::Dsp,
            48_000,
            RateRatio::integer(1),
            true,
        );
        audivane_io_core::driver::EngineAudioProcessor::process_block(
            &mut h.proc,
            SinkChoice::Dsp,
            &inp,
            &inp,
            &mut out,
            2,
            RateRatio::integer(1),
            48_000,
            0,
        );
        all.extend_from_slice(&out);
    }
    while h.recycle_rx.pop().is_ok() {}
    all
}

/// What a -6 dBFS 1 kHz tone at 44.1 kHz played to `sink` at `ratio`
/// gives ([`tone_at`]): peak (dBFS) of the last block, whether a block
/// was silent.
fn tone_peak_44k(h: &mut BuilderProcHarness, sink: SinkChoice, ratio: RateRatio) -> (f64, bool) {
    let t = tone_at(h, 44_100, sink, ratio);
    (t.peak_db, t.silent)
}

struct Tone {
    peak_db: f64,
    silent: bool,
    /// The last block repeats every frame `ratio` times (sample and
    /// hold instead of a resampler).
    repeated: bool,
}

/// A -6 dBFS 1 kHz tone at `rate` played to `sink` at `ratio`.
fn tone_at(h: &mut BuilderProcHarness, rate: u32, sink: SinkChoice, ratio: RateRatio) -> Tone {
    let block_in = 1024usize;
    let amp = 10.0_f64.powf(-6.0 / 20.0);
    let step = 2.0 * std::f64::consts::PI * 1000.0 / f64::from(rate);
    let mut phase = 0.0_f64;
    let mut pos = 0u64;
    let mut peak = 0.0_f64;
    let mut silent = false;
    let mut repeated = false;
    for b in 0..40 {
        let mut inp = Vec::with_capacity(block_in * 2);
        for _ in 0..block_in {
            let s = (phase.sin() * amp) as f32;
            inp.push(s);
            inp.push(s);
            phase += step;
        }
        let mut out = vec![0_i32; ratio.frames_out(pos, block_in) * 2];
        audivane_io_core::driver::EngineAudioProcessor::poll_updates(
            &mut h.proc,
            sink,
            rate,
            ratio,
            true,
        );
        audivane_io_core::driver::EngineAudioProcessor::process_block(
            &mut h.proc,
            sink,
            &inp,
            &inp,
            &mut out,
            2,
            ratio,
            rate,
            pos,
        );
        pos += block_in as u64;
        // The filter delay fills the first blocks with its ramp-in.
        if b >= 4 {
            silent |= out.iter().all(|&v| v == 0);
        }
        if b == 39 {
            for &v in out.iter().step_by(2) {
                peak = peak.max((v as f64).abs() / 2_147_483_648.0);
            }
            let k = ratio.up as usize;
            repeated = ratio.down == 1
                && k > 1
                && out
                    .chunks(2 * k)
                    .all(|f| f.chunks(2).all(|frame| frame == &f[..2]));
        }
    }
    while h.recycle_rx.pop().is_ok() {}
    Tone {
        peak_db: 20.0 * peak.log10(),
        silent,
        repeated,
    }
}

#[test]
fn a_newer_swap_never_strands_a_resume() {
    // A reopen at 160/147 gates its resume on the chain it negotiated;
    // edits land before the RT thread takes it (latest wins). The
    // resume completes on the newest chain. (A switch to Direct in
    // between is the RT thread's: it reopens when the DSP sink's chain
    // would not fit.)
    let cross = RateRatio::new(160, 147);
    let mut cfg = test_cfg();
    cfg.chain.upsampler = audivane_dsp_core::resample::ManualConfig {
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
    let swap_seq = h.state.next_swap_seq;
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
    assert_eq!(h.state.next_swap_seq, swap_seq, "nor rebuilds the master");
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
    assert_eq!(h.state.next_swap_seq, swap_seq);
}

#[test]
fn apply_config_varispeed_only_change_skips_chain_rebuild_and_checks_budget() {
    let r = RateRatio::new(147, 160);
    let mut cfg = test_cfg();
    cfg.chain.upsampler = audivane_dsp_core::resample::ManualConfig {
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
    let swap_seq_before = h.state.next_swap_seq;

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
    assert_eq!(h.state.next_swap_seq, swap_seq_before);

    // At 48 kHz x1, enabling varispeed via set_config skips the chain
    // rebuild and bumps varispeed_requests.
    let cfg48 = test_cfg();
    let mut h48 = BuilderProcHarness::new(cfg48.clone());
    h48.negotiate(48_000, RateRatio::ONE, SinkChoice::Dsp, SampleFormat::S32);
    let seq48 = h48.state.next_swap_seq;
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
        h48.state.next_swap_seq, seq48,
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
    cfg.chain.upsampler = audivane_dsp_core::resample::ManualConfig {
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
    heavy.chain.upsampler = audivane_dsp_core::resample::ManualConfig {
        target: RateTarget::Rate(705_600),
        taps: 80,
        taps_unit: audivane_protocol::TapsUnit::Input,
        cutoff: 0.95,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    h.state.in_flight_cfgs.push((99, heavy));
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
fn direct_and_dsp_off_play_bypass_at_x1_only() {
    // The EQ cuts the tone by 6 dB; only DSP on applies it. Direct and
    // DSP off open x1 only and play the samples unchanged; Direct away
    // from x1 (between a sink switch and its x1 reopen) is silent and
    // says so, never a chain.
    let mut on = test_cfg();
    on.chain.upsampler.target = RateTarget::Ratio(2);
    on.chain.eq = Some(eq_profile(0.0, -6.0));
    let mut off = on.clone();
    off.dsp_enabled = false;
    let x2 = RateRatio::integer(2);
    let negotiated = |h: &mut BuilderProcHarness, sink, ratio| {
        h.negotiate(48_000, ratio, sink, SampleFormat::S32)
    };
    let mut h = BuilderProcHarness::new(on.clone());
    negotiated(&mut h, SinkChoice::Dsp, x2);
    let t = tone_at(&mut h, 48_000, SinkChoice::Dsp, x2);
    assert!(!t.silent && !t.repeated);
    assert!((t.peak_db + 12.0).abs() < 0.5, "DSP: {:.2} dBFS", t.peak_db);

    // Still at x2 when the switch to Direct lands: nothing plays.
    let t = tone_at(&mut h, 48_000, SinkChoice::Direct, x2);
    assert!(t.peak_db.is_infinite() && t.silent);
    assert!(h.proc.meters().bypass_muted());
    // Direct's x1 reopen: the samples unchanged, no chain to wait for.
    let chain = negotiated(&mut h, SinkChoice::Direct, RateRatio::ONE);
    assert!(chain.required_chain_seq.is_none());
    let t = tone_at(&mut h, 48_000, SinkChoice::Direct, RateRatio::ONE);
    assert!(!t.silent);
    assert!(
        (t.peak_db + 6.0).abs() < 0.05,
        "Direct: {:.2} dBFS",
        t.peak_db
    );
    assert!(!h.proc.meters().bypass_muted());

    // DSP off on the DSP sink: x1, bypass.
    let mut h = BuilderProcHarness::new(off);
    negotiated(&mut h, SinkChoice::Dsp, RateRatio::ONE);
    let (db, silent) = tone_peak_44k(&mut h, SinkChoice::Dsp, RateRatio::ONE);
    assert!(!silent);
    assert!((db + 6.0).abs() < 0.05, "DSP off: {db:.2} dBFS");
    assert!(!h.mirror.dsp_has_effect.load(Ordering::Acquire));
}

/// The engine leg never touches a native rate: Direct and DSP off at
/// x1 stay an exact copy and wait for no chain, in engine mode.
#[test]
fn native_rates_stay_bit_perfect_with_the_engine_resampler() {
    let mut cfg = test_cfg();
    assert_eq!(cfg.rate.bypass_resampler, BypassResampler::Engine);
    cfg.chain.eq = Some(eq_profile(0.0, -6.0));
    cfg.chain.upsampler.target = RateTarget::Ratio(4);
    let mut off = cfg.clone();
    off.dsp_enabled = false;
    for (c, sink) in [(cfg, SinkChoice::Direct), (off, SinkChoice::Dsp)] {
        let mut h = BuilderProcHarness::new(c);
        let chain = h.negotiate(44_100, RateRatio::ONE, sink, SampleFormat::S32);
        // Direct waits for no chain (DSP off gates its x1 bypass chain).
        if sink == SinkChoice::Direct {
            assert!(chain.required_chain_seq.is_none());
        }
        audivane_io_core::driver::EngineAudioProcessor::poll_updates(
            &mut h.proc,
            sink,
            44_100,
            RateRatio::ONE,
            true,
        );
        assert_eq!(
            h.proc.mode(sink, RateRatio::ONE),
            processor::PlayMode::Bypass
        );
        assert!(
            audivane_io_core::driver::EngineAudioProcessor::is_chain_ready(
                &h.proc,
                sink,
                RateRatio::ONE,
                None
            )
        );
        let inp: Vec<f32> = (0..2048)
            .map(|i| ((i as f32) * 0.37).sin() * 0.7 + (i % 3) as f32 * 1e-7)
            .collect();
        let mut want = vec![0_i32; inp.len()];
        audivane_dsp_core::bypass::f32_to_i32(&inp, &mut want);
        let mut out = vec![0_i32; inp.len()];
        audivane_io_core::driver::EngineAudioProcessor::process_block(
            &mut h.proc,
            sink,
            &inp,
            &inp,
            &mut out,
            2,
            RateRatio::ONE,
            44_100,
            0,
        );
        assert_eq!(out, want, "{sink:?} is not an exact copy");
        assert_eq!(
            audivane_io_core::driver::EngineAudioProcessor::latency_out_frames(&h.proc, sink),
            0
        );
        let st = h
            .mirror
            .bypass_status(
                EngineState::Playing,
                true,
                Some(sink),
                RateRatio::ONE,
                false,
            )
            .unwrap();
        assert!(!st.active && st.reason.is_none());
    }
}

/// A resample-only chain that fails to build at run time tells the
/// driver to fall back to PipeWire (no chain, no gate), and status says
/// why once the graph is back at a native rate.
#[test]
fn an_unbuildable_resample_chain_falls_back_to_pipewire() {
    let mut h = BuilderProcHarness::new(test_cfg());
    // No engine rate converts to 3.072 MHz (a term above 4096).
    let r = RateRatio::from_rates(44_100, 3_072_000);
    let chain = h.negotiate(44_100, r, SinkChoice::Direct, SampleFormat::S32);
    assert!(chain.bypass_unbuildable);
    assert!(chain.required_chain_seq.is_none() && !chain.fatal);
    let st = h
        .mirror
        .bypass_status(
            EngineState::Playing,
            true,
            Some(SinkChoice::Direct),
            RateRatio::ONE,
            false,
        )
        .unwrap();
    assert!(!st.active);
    assert!(st.reason.unwrap().contains("PipeWire converts instead"));
    // A successful build clears it.
    let ok = RateRatio::from_rates(44_100, 48_000);
    let chain = h.negotiate(44_100, ok, SinkChoice::Direct, SampleFormat::S32);
    assert!(!chain.bypass_unbuildable);
    let st = h
        .mirror
        .bypass_status(
            EngineState::Playing,
            true,
            Some(SinkChoice::Direct),
            RateRatio::ONE,
            false,
        )
        .unwrap();
    assert!(st.reason.is_none());
    // PipeWire mode: no engine leg in status reasons.
    let mut pw = test_cfg();
    pw.rate.bypass_resampler = BypassResampler::Pipewire;
    let h = BuilderProcHarness::new(pw);
    let st = h
        .mirror
        .bypass_status(
            EngineState::Playing,
            true,
            Some(SinkChoice::Direct),
            ok,
            true,
        )
        .unwrap();
    assert_eq!(st.mode, BypassResampler::Pipewire);
    assert!(!st.active && st.reason.is_none());
}

#[test]
fn an_edit_waiting_for_a_design_keeps_the_previous_chain_then_swaps() {
    // DSP on at 160/147, then DSP off while the resample-only design is
    // still running: the DSP chain keeps playing (no silence), and the
    // resample-only chain swaps in once the design is done.
    let r = RateRatio::from_rates(44_100, 48_000);
    let mut on = test_cfg();
    on.chain.upsampler = UpsamplerConfig {
        target: RateTarget::Rate(48_000),
        ..crate::control::config::bypass_upsampler()
    };
    let mut off = on.clone();
    off.dsp_enabled = false;
    let mut h = BuilderProcHarness::new(on.clone());
    let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let g = Arc::clone(&gate);
    let real = bypass_chain_builder();
    h.state.designer = bypass_design::BypassDesigner::new(Arc::new(move |k| {
        let (open, cv) = &*g;
        let mut open = open.lock().unwrap();
        while !*open {
            open = cv.wait(open).unwrap();
        }
        real(k)
    }));
    let mut key = probed(&dac(&[48_000]));
    key.graph_rate = 44_100;
    h.state.negotiated_key = Some(key);
    let n = h.state.apply_negotiated(
        44_100,
        r,
        SinkChoice::Dsp,
        SampleFormat::S32,
        &h.mirror,
        &h.ab_atomic,
        None,
    );
    assert!(n.required_chain_seq.is_some() && !n.bypass_pending);
    assert!(!tone_at(&mut h, 44_100, SinkChoice::Dsp, r).silent);
    let reopen = h
        .state
        .apply_config(
            &off,
            &h.mirror,
            EngineState::Playing,
            44_100,
            Some(SinkChoice::Dsp),
            None,
        )
        .unwrap();
    assert!(!reopen);
    assert!(!h.state.last_built_resample);
    assert!(h.state.pending_resample.is_some());
    // DSP is off, its chain still plays until the design is done.
    let t = tone_at(&mut h, 44_100, SinkChoice::Dsp, r);
    assert!(!t.silent && !h.proc.meters().bypass_muted());
    assert!(!h.proc.chain_fits(SinkChoice::Dsp, r));
    {
        let (open, cv) = &*gate;
        *open.lock().unwrap() = true;
        cv.notify_all();
    }
    h.wait_bypass_designs();
    assert!(h.state.last_built_resample);
    let t = tone_at(&mut h, 44_100, SinkChoice::Dsp, r);
    assert!(!t.silent);
    assert!(h.proc.chain_fits(SinkChoice::Dsp, r));
}

type DesignGate = Arc<(Mutex<bool>, std::sync::Condvar)>;

/// A designer whose builds wait until [`open_design_gate`], then build
/// the real chain, or fail for keys `fails` picks.
fn gated_designer(
    fails: impl Fn(&bypass_design::DesignKey) -> bool + Send + Sync + 'static,
) -> (bypass_design::BypassDesigner<ActiveChain>, DesignGate) {
    let gate: DesignGate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let g = Arc::clone(&gate);
    let real = bypass_chain_builder();
    let designer = bypass_design::BypassDesigner::new(Arc::new(move |k| {
        let (open, cv) = &*g;
        let mut open = open.lock().unwrap();
        while !*open {
            open = cv.wait(open).unwrap();
        }
        drop(open);
        if fails(k) {
            Err("no design for this test".into())
        } else {
            real(k)
        }
    }));
    (designer, gate)
}

fn open_design_gate(gate: &DesignGate) {
    let (open, cv) = &**gate;
    *open.lock().unwrap() = true;
    cv.notify_all();
}

/// DSP on at 160/147 (44.1 kHz into a 48 kHz-only DAC), negotiated,
/// with `designer` for the resample-only chain.
fn dsp_on_at_160_147(
    designer: bypass_design::BypassDesigner<ActiveChain>,
) -> (BuilderProcHarness, EngineConfig, RateRatio) {
    let r = RateRatio::from_rates(44_100, 48_000);
    let mut on = test_cfg();
    on.chain.upsampler = UpsamplerConfig {
        target: RateTarget::Rate(48_000),
        ..crate::control::config::bypass_upsampler()
    };
    let mut h = BuilderProcHarness::new(on.clone());
    h.state.designer = designer;
    let mut key = probed(&dac(&[48_000]));
    key.graph_rate = 44_100;
    h.state.negotiated_key = Some(key);
    let n = h.state.apply_negotiated(
        44_100,
        r,
        SinkChoice::Dsp,
        SampleFormat::S32,
        &h.mirror,
        &h.ab_atomic,
        None,
    );
    assert!(n.required_chain_seq.is_some() && !n.bypass_pending);
    assert!(!tone_at(&mut h, 44_100, SinkChoice::Dsp, r).silent);
    (h, on, r)
}

#[test]
fn a_failed_design_ends_a_dsp_toggles_hold() {
    // As above, but the design fails: the DSP chain stops playing (DSP
    // is off) and the pair falls silent, as a toggle with no chain on
    // its way does, with the reason in status.
    let (designer, gate) = gated_designer(|_| true);
    let (mut h, on, r) = dsp_on_at_160_147(designer);
    let mut off = on.clone();
    off.dsp_enabled = false;
    for cfg in [off.clone(), {
        let mut q = off.clone();
        q.volume.volume_db = -10.0;
        q
    }] {
        h.state
            .apply_config(
                &cfg,
                &h.mirror,
                EngineState::Playing,
                44_100,
                Some(SinkChoice::Dsp),
                None,
            )
            .unwrap();
    }
    assert!(!tone_at(&mut h, 44_100, SinkChoice::Dsp, r).silent);
    open_design_gate(&gate);
    h.wait_bypass_designs();
    assert!(h.state.pending_resample.is_none() && !h.state.last_built_resample);
    let t = tone_at(&mut h, 44_100, SinkChoice::Dsp, r);
    assert!(t.silent && h.proc.meters().bypass_muted());
    // (Status once the driver's fallback opened at 48 kHz, x1.)
    let reason = h
        .mirror
        .bypass_status(
            EngineState::Playing,
            true,
            Some(SinkChoice::Dsp),
            RateRatio::ONE,
            false,
        )
        .and_then(|s| s.reason);
    assert!(
        reason
            .as_deref()
            .is_some_and(|r| r.contains("no design for this test")),
        "{reason:?}"
    );
}

/// Streams a steady half-scale 50 Hz tone through the DSP sink at 44.1
/// kHz into a 48 kHz-only DAC (160/147), with `from` negotiated, and
/// applies `to` live (a DSP toggle at the same ratio: no reopen) after
/// 20 blocks. Returns the left channel, in full scale.
fn stream_across_dsp_toggle(from: &EngineConfig, to: &EngineConfig) -> Vec<f64> {
    let r = RateRatio::from_rates(44_100, 48_000);
    let mut h = BuilderProcHarness::new(from.clone());
    let mut key = probed(&dac(&[48_000]));
    key.graph_rate = 44_100;
    h.state.negotiated_key = Some(key);
    let n = h.negotiate(44_100, r, SinkChoice::Dsp, SampleFormat::S32);
    assert!(!n.bypass_unbuildable && n.error.is_none());
    h.wait_bypass_designs();
    let block_in = 1024usize;
    let step = 2.0 * std::f64::consts::PI * 50.0 / 44_100.0;
    let mut phase = 0.0_f64;
    let mut pos = 0u64;
    let mut left = Vec::new();
    for b in 0..80 {
        if b == 20 {
            let reopen = h
                .state
                .apply_config(
                    to,
                    &h.mirror,
                    EngineState::Playing,
                    44_100,
                    Some(SinkChoice::Dsp),
                    None,
                )
                .unwrap();
            assert!(!reopen);
        }
        if b > 20 {
            h.wait_bypass_designs();
        }
        let mut inp = Vec::with_capacity(block_in * 2);
        for _ in 0..block_in {
            let v = (phase.sin() * 0.5) as f32;
            inp.extend([v, v]);
            phase += step;
        }
        let mut out = vec![0_i32; r.frames_out(pos, block_in) * 2];
        audivane_io_core::driver::EngineAudioProcessor::poll_updates(
            &mut h.proc,
            SinkChoice::Dsp,
            44_100,
            r,
            true,
        );
        audivane_io_core::driver::EngineAudioProcessor::process_block(
            &mut h.proc,
            SinkChoice::Dsp,
            &inp,
            &inp,
            &mut out,
            2,
            r,
            44_100,
            pos,
        );
        pos += block_in as u64;
        left.extend(
            out.iter()
                .step_by(2)
                .map(|&v| f64::from(v) / 2_147_483_648.0),
        );
        while h.recycle_rx.pop().is_ok() {}
    }
    left
}

/// The largest step between adjacent samples after the toggle, against
/// the tone's own steady step before it.
fn toggle_steps(left: &[f64]) -> (f64, f64) {
    let per_block = left.len() / 80;
    let steady = left[10 * per_block..20 * per_block]
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f64::max);
    let after = left[19 * per_block..]
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f64::max);
    (steady, after)
}

#[test]
fn a_same_ratio_dsp_toggle_never_steps() {
    // DSP on with the bypass resampler's own design (equal latency: a
    // crossfade), and with a linear-phase design and an EQ (other
    // latency: a fade through silence), both directions. No adjacent
    // samples step more than the tone itself does, plus a small bound.
    let mut same = test_cfg();
    same.chain.upsampler = UpsamplerConfig {
        target: RateTarget::Rate(48_000),
        ..crate::control::config::bypass_upsampler()
    };
    let mut other = test_cfg();
    other.chain.upsampler = audivane_dsp_core::resample::ManualConfig {
        target: RateTarget::Rate(48_000),
        taps: 64,
        taps_unit: audivane_protocol::TapsUnit::Input,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    other.chain.eq = Some(eq_profile(0.0, -1.0));
    for on in [same, other] {
        let mut off = on.clone();
        off.dsp_enabled = false;
        for (from, to, what) in [(&on, &off, "on -> off"), (&off, &on, "off -> on")] {
            let left = stream_across_dsp_toggle(from, to);
            let (steady, after) = toggle_steps(&left);
            assert!(steady > 0.001, "{what}: no steady tone ({steady})");
            assert!(
                after <= steady + 0.005,
                "{what}: a step of {after:.6} against the tone's {steady:.6}"
            );
            // And it keeps playing: no block falls silent.
            let per_block = left.len() / 80;
            for (b, chunk) in left.chunks(per_block).enumerate().skip(5) {
                let peak = chunk.iter().fold(0.0_f64, |m, v| m.max(v.abs()));
                assert!(peak > 0.05, "{what}: block {b} is silent ({peak})");
            }
        }
    }
}

#[test]
fn s16_device_dithers_at_16_bits_even_when_configured_for_24() {
    // "Dither to 24" (the default) with an EQ so the chain is active.
    let mut cfg = test_cfg();
    cfg.chain.eq = Some(eq_profile(-1.0, -1.0));
    cfg.chain.output.bits = 24;
    cfg.chain.output.dither = audivane_protocol::DitherKind::Tpdf;

    // Device negotiated S16 (e.g. a 48 kHz-only USB speaker): every sample must
    // already be a 16-bit value with dither noise in it, so the S16
    // packer drops nothing.
    let mut h = BuilderProcHarness::new(cfg.clone());
    h.negotiate(
        48_000,
        RateRatio::integer(1),
        SinkChoice::Dsp,
        SampleFormat::S16,
    );
    let out = render_quiet_tone(&mut h);
    let tail = &out[out.len() / 2..];
    assert!(
        tail.iter().all(|s| s & 0xFFFF == 0),
        "not quantized to 16 bits"
    );
    let distinct: std::collections::HashSet<i32> = tail.iter().copied().collect();
    assert!(distinct.len() >= 3, "no dither at 16 bits: {distinct:?}");

    // Same config on an S32 device keeps dithering at 24 bits: the low
    // 16 bits carry signal.
    let mut h = BuilderProcHarness::new(cfg);
    h.negotiate(
        48_000,
        RateRatio::integer(1),
        SinkChoice::Dsp,
        SampleFormat::S32,
    );
    let out = render_quiet_tone(&mut h);
    let tail = &out[out.len() / 2..];
    assert!(tail.iter().all(|s| s & 0xFF == 0));
    assert!(
        tail.iter().any(|s| s & 0xFFFF != 0),
        "24-bit dither expected"
    );
}

#[test]
fn an_edit_never_discards_the_chain_a_reopen_waits_for() {
    // 48 kHz x1 with a 48 kHz target; the swap queue is full of edits.
    // The graph moves to 44.1 kHz: the negotiated 160/147 chain is
    // deferred, and an EQ edit lands before it is published. The edit
    // must build for 44.1 kHz at 160/147 too, so the resume completes.
    let cross = RateRatio::new(160, 147);
    let mut cfg = test_cfg();
    cfg.chain.upsampler = audivane_dsp_core::resample::ManualConfig {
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
    while h.state.pending_publication.is_none() {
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
    assert!(h.state.pending_publication.is_some());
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
    assert!(h.state.pending_publication.is_none());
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

pub(super) fn temp_ir_path(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "audivane_engine_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("ir.wav")
}

fn write_test_ir(path: &std::path::Path, rate: u32) {
    use hound::{SampleFormat as WavFormat, WavSpec, WavWriter};
    let spec = WavSpec {
        channels: 1,
        sample_rate: rate,
        bits_per_sample: 32,
        sample_format: WavFormat::Float,
    };
    let mut w = WavWriter::create(path, spec).unwrap();
    for i in 0..64 {
        w.write_sample(if i == 0 { 1.0_f32 } else { 0.0 }).unwrap();
    }
    w.finalize().unwrap();
}

fn conv_cfg(path: &std::path::Path) -> ConvolutionConfig {
    ConvolutionConfig {
        name: None,
        enabled: true,
        ir_path: path.to_path_buf(),
        gain_db: 0.0,
        matrix: None,
        calibration: false,
    }
}

fn guarded_cfg(convs: Vec<ConvolutionConfig>) -> EngineConfig {
    let mut cfg = test_cfg();
    cfg.chain.limiter.mode = audivane_protocol::LimiterMode::AutoHeadroom;
    cfg.chain.convolution = convs;
    cfg
}

fn gained(path: &std::path::Path, gain_db: f64) -> ConvolutionConfig {
    ConvolutionConfig {
        gain_db,
        ..conv_cfg(path)
    }
}

/// Over the boost cap is refused (chain A, A/B side B, a matrix row
/// that sums its entries); under it passes.
#[test]
fn convolution_over_the_boost_cap_is_refused() {
    let ir = temp_ir_path("conv_cap");
    write_test_ir(&ir, 48_000);
    let mut cache = IrCache::new();

    validate_engine_config(&guarded_cfg(vec![gained(&ir, 11.0)]), &mut cache, 48_000).unwrap();
    let err = validate_engine_config(&guarded_cfg(vec![gained(&ir, 13.0)]), &mut cache, 48_000)
        .unwrap_err();
    assert_eq!(err.code, RpcError::INVALID_PARAMS);
    assert!(
        err.message.contains("+13.0 dB on L") && err.message.contains("+12.0 dB cap"),
        "{err}"
    );
    // Two items in series add up.
    assert!(
        validate_engine_config(
            &guarded_cfg(vec![gained(&ir, 7.0), gained(&ir, 7.0)]),
            &mut cache,
            48_000
        )
        .is_err()
    );
    // The cap is a setting.
    let mut raised = guarded_cfg(vec![gained(&ir, 13.0)]);
    raised.convolution_safety.max_boost_db = 14.0;
    validate_engine_config(&raised, &mut cache, 48_000).unwrap();
    raised.convolution_safety.max_boost_db = 30.0;
    assert!(validate_engine_config(&raised, &mut cache, 48_000).is_err());

    // A/B side B over the cap: refused, naming side B.
    let mut ab = guarded_cfg(Vec::new());
    ab.ab = Some(AbConfig {
        level: LevelMatch::Off,
        headroom: Default::default(),
        ..AbConfig::chain(ChainConfig {
            convolution: vec![gained(&ir, 13.0)],
            ..ab.chain.clone()
        })
    });
    let err = validate_engine_config(&ab, &mut cache, 48_000).unwrap_err();
    assert!(err.message.starts_with("A/B side B:"), "{err}");
    if let Some(b) = ab.ab.as_mut() {
        b.chain_b.convolution = vec![gained(&ir, 6.0)];
    }
    validate_engine_config(&ab, &mut cache, 48_000).unwrap();

    // A matrix row sums its entries: +7 dB from each input into L is
    // +13 dB there, each entry alone under the cap.
    let entry = |input, output, gain_db| audivane_protocol::MatrixEntry {
        input,
        output,
        ir_path: ir.clone(),
        channel: None,
        gain_db,
    };
    let matrix = |entries| ConvolutionConfig {
        name: None,
        enabled: true,
        ir_path: Default::default(),
        gain_db: 0.0,
        matrix: Some(entries),
        calibration: false,
    };
    let over = matrix(vec![entry(0, 0, 7.0), entry(1, 0, 7.0), entry(1, 1, 0.0)]);
    let err = validate_engine_config(&guarded_cfg(vec![over]), &mut cache, 48_000).unwrap_err();
    assert!(err.message.contains("+13.0 dB on L"), "{err}");
    let under = matrix(vec![entry(0, 0, 5.0), entry(1, 0, 5.0), entry(1, 1, 0.0)]);
    validate_engine_config(&guarded_cfg(vec![under]), &mut cache, 48_000).unwrap();
}

fn expected_fallback_db() -> f64 {
    // -6 dBFS test sine through the -3 dB preamp, convolution disabled.
    -9.0
}

/// The key of an open on the probed device `caps` (any format).
fn probed(caps: &audivane_protocol::ipc::DeviceCapabilities) -> NegotiatedKey {
    NegotiatedKey {
        graph_rate: 0,
        rates: audivane_io_core::lifecycle::DeviceRates::playable(Some(caps), &[]),
        refused: Rungs::EMPTY,
        transient: Rungs::EMPTY,
        generation: 0,
        session: 0,
    }
}

fn dac(rates: &[u32]) -> audivane_protocol::ipc::DeviceCapabilities {
    use audivane_protocol::ipc::{FormatCapability, RateCapability};
    audivane_protocol::ipc::DeviceCapabilities {
        device: "hw:Loopback,0,0".into(),
        channels: 2,
        channels_min: 2,
        channels_max: 2,
        rates: rates
            .iter()
            .map(|&rate| RateCapability {
                rate,
                formats: vec![FormatCapability {
                    format: SampleFormat::S32,
                    sbits: Some(32),
                }],
            })
            .collect(),
        rate_min: rates.iter().copied().min().unwrap_or(0),
        rate_max: rates.iter().copied().max().unwrap_or(0),
        formats: vec![SampleFormat::S32],
        modes: Vec::new(),
    }
}

#[test]
fn failed_ratio_changing_rebuild_plays_fallback_chain_and_reports_error() {
    let ir_path = temp_ir_path("ratio_fallback");
    write_test_ir(&ir_path, 48_000);

    let mut h = BuilderProcHarness::new(test_cfg());
    let mut cfg = test_cfg();
    cfg.chain.eq = Some(eq_profile(-3.0, 0.0));
    cfg.chain.convolution = vec![conv_cfg(&ir_path)];
    cfg.chain.upsampler = audivane_dsp_core::resample::ManualConfig {
        target: RateTarget::Ratio(4),
        taps: 1024,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    // Apply at 44.1 kHz: the IR is validated and cached for 44.1 kHz.
    assert!(
        h.state
            .apply_config(&cfg, &h.mirror, EngineState::Ready, 44_100, None, None)
            .unwrap()
    );

    // The IR becomes unavailable before the ratio-changing reopen to 48 kHz x4.
    std::fs::remove_file(&ir_path).unwrap();

    let neg = h.negotiate(
        48_000,
        RateRatio::integer(4),
        SinkChoice::Dsp,
        SampleFormat::S32,
    );
    assert!(
        !neg.fatal,
        "a convolution failure must fall back to a ratio-valid chain"
    );
    let err = neg
        .error
        .clone()
        .expect("rebuild failure must be surfaced in status");
    assert!(err.contains("IR"), "unexpected error: {err}");
    assert!(
        h.mirror
            .chain_error()
            .is_some_and(|e| e.contains("fallback")),
        "status must report the degraded fallback chain"
    );

    // The fallback chain still satisfies the resume gate's ratio check, so
    // playback resumes instead of staying in `Switching` forever.
    let seq = neg
        .required_chain_seq
        .expect("fallback chain must be published for the resume gate");
    assert!(
        !audivane_io_core::driver::EngineAudioProcessor::is_chain_ready(
            &h.proc,
            SinkChoice::Dsp,
            RateRatio::integer(4),
            Some(seq)
        )
    );
    audivane_io_core::driver::EngineAudioProcessor::poll_updates(
        &mut h.proc,
        SinkChoice::Dsp,
        48_000,
        RateRatio::integer(4),
        false,
    );
    assert!(
        audivane_io_core::driver::EngineAudioProcessor::is_chain_ready(
            &h.proc,
            SinkChoice::Dsp,
            RateRatio::integer(4),
            Some(seq)
        )
    );

    // EQ survived the fallback; only convolution was disabled.
    let db = h.measure_1khz_peak_db(4);
    assert!(
        (db - expected_fallback_db()).abs() < 0.2,
        "expected {:.1} dBFS fallback, got {db:.3}",
        expected_fallback_db()
    );

    let _ = std::fs::remove_dir_all(ir_path.parent().unwrap());
}

#[test]
fn matrix_convolution_sums_inputs_into_one_output() {
    let ir1 = temp_ir_path("matrix_ir_1");
    let ir2 = temp_ir_path("matrix_ir_2");
    write_test_ir(&ir1, 48_000);
    write_test_ir(&ir2, 48_000);

    let mut h = BuilderProcHarness::new(test_cfg());
    let mut cfg = test_cfg();
    let entry = |input, path: &std::path::Path| audivane_protocol::MatrixEntry {
        input,
        output: 0,
        ir_path: path.to_path_buf(),
        channel: None,
        gain_db: -6.0,
    };
    cfg.chain.convolution = vec![ConvolutionConfig {
        name: Some("Sub".into()),
        enabled: true,
        ir_path: Default::default(),
        gain_db: 0.0,
        matrix: Some(vec![entry(0, &ir1), entry(1, &ir2)]),
        calibration: false,
    }];
    assert!(
        !h.state
            .apply_config(&cfg, &h.mirror, EngineState::Ready, 48_000, None, None)
            .unwrap()
    );
    audivane_io_core::driver::EngineAudioProcessor::poll_updates(
        &mut h.proc,
        SinkChoice::Dsp,
        48_000,
        RateRatio::integer(1),
        false,
    );
    // The same -6 dBFS sine on L and R, each through -6 dB, summed into
    // the left output: -6 dBFS (one input alone would read -12).
    let db = h.measure_1khz_peak_db(1);
    assert!(
        (db - (-6.0)).abs() < 0.2,
        "expected -6.0 dBFS from the matrix sum, got {db:.3}"
    );

    // An entry out of range is refused with the chain's channels named.
    let mut bad = cfg.clone();
    bad.chain.convolution[0].matrix.as_mut().unwrap()[1].input = 2;
    let err = h
        .state
        .apply_config(&bad, &h.mirror, EngineState::Ready, 48_000, None, None)
        .unwrap_err();
    assert!(err.message.contains("must be below 2"), "{}", err.message);

    let _ = std::fs::remove_dir_all(ir1.parent().unwrap());
    let _ = std::fs::remove_dir_all(ir2.parent().unwrap());
}

fn binaural_cfg(path: &str) -> EngineConfig {
    let mut cfg = test_cfg();
    cfg.chain.crossfeed = Some(audivane_protocol::CrossfeedConfig {
        enabled: true,
        mode: audivane_protocol::CrossfeedMode::Binaural,
        binaural_path: path.into(),
        ..Default::default()
    });
    cfg
}

const BINAURAL_FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../brir/tests/fixtures/simple_free_field_hrir.sofa"
);

#[test]
fn builds_a_binaural_crossfeed_from_a_sofa_file() {
    let mut cache = IrCache::new();
    let cfg = binaural_cfg(BINAURAL_FIXTURE);
    let (_chain, _, has_effect) =
        build_active_chain(&cfg, &mut cache, 48_000, RateRatio::integer(1), AbSide::A).unwrap();
    assert!(has_effect);
    // The guards read the same file: the tiny synthetic set is far under
    // the boost cap.
    let safety = cfg.convolution_safety;
    // Warnings for the flat synthetic responses are expected (DC gain,
    // limiter off); the cap itself must not refuse the build.
    check_chain_conv(&cfg.chain, AbSide::A, &safety, &mut cache, 48_000)
        .expect("the binaural rows are under the cap");
}

#[test]
fn dsp_off_with_a_binaural_ab_side_still_estimates_its_gains() {
    let mut cache = IrCache::new();
    let mut cfg = binaural_cfg(BINAURAL_FIXTURE);
    cfg.dsp_enabled = false;
    cfg.ab = Some(audivane_protocol::ipc::AbConfig::chain(
        ChainConfig::neutral(),
    ));
    let (chain, _, effect) =
        build_active_chain(&cfg, &mut cache, 48_000, RateRatio::integer(1), AbSide::A).unwrap();
    assert!(matches!(chain, ActiveChain::Bypass));
    assert!(!effect);
}

#[test]
fn a_missing_binaural_file_fails_the_build() {
    let mut cache = IrCache::new();
    let cfg = binaural_cfg("/nonexistent/audivane-test.sofa");
    let err = match build_active_chain(&cfg, &mut cache, 48_000, RateRatio::integer(1), AbSide::A) {
        Err(e) => e,
        Ok(_) => panic!("a missing binaural file must fail the build"),
    };
    assert_eq!(err.code, RpcError::INVALID_PARAMS);
    assert!(err.message.contains("could not open"), "{}", err.message);
}

#[test]
fn the_binaural_mode_needs_a_file() {
    let cfg = audivane_protocol::CrossfeedConfig {
        enabled: true,
        mode: audivane_protocol::CrossfeedMode::Binaural,
        ..Default::default()
    };
    let err = crate::control::config::validate_crossfeed("chain.crossfeed", &cfg).unwrap_err();
    assert!(err.contains("binaural_path"), "{err}");
    // The stage itself refuses to run without a loaded set.
    let err = audivane_dsp_core::crossfeed::Crossfeed::try_new(&cfg, 48_000.0, 2).unwrap_err();
    assert!(
        matches!(
            err,
            audivane_dsp_core::crossfeed::CrossfeedError::Binaural(_)
        ),
        "{err:?}"
    );
}

#[test]
fn binaural_ear_trims_are_finite_and_bounded() {
    let mut cfg = binaural_cfg(BINAURAL_FIXTURE).chain.crossfeed.unwrap();
    let validate = |cfg: &audivane_protocol::CrossfeedConfig| {
        crate::control::config::validate_crossfeed("chain.crossfeed", cfg)
    };
    cfg.binaural_left_trim_db = -12.0;
    cfg.binaural_right_trim_db = 12.0;
    validate(&cfg).unwrap();
    for bad in [-12.1, 12.1, f64::NAN, f64::INFINITY] {
        cfg.binaural_left_trim_db = bad;
        assert!(
            validate(&cfg)
                .unwrap_err()
                .contains("binaural_left_trim_db")
        );
        cfg.binaural_left_trim_db = 0.0;
        cfg.binaural_right_trim_db = bad;
        assert!(
            validate(&cfg)
                .unwrap_err()
                .contains("binaural_right_trim_db")
        );
        cfg.binaural_right_trim_db = 0.0;
    }
}

fn row(peak_db: f64) -> audivane_dsp_core::conv_safety::RowGain {
    audivane_dsp_core::conv_safety::RowGain {
        output: 0,
        peak_db,
        low_db: -20.0,
        low_hz: 10.0,
    }
}

#[test]
fn a_measured_crossfeed_gets_its_own_boost_cap() {
    let safety = audivane_protocol::ipc::ConvolutionSafety::default();
    let chain = test_cfg().chain;
    let guard = |gains: &[audivane_dsp_core::conv_safety::RowGain], cap| {
        conv_guard(&chain, AbSide::A, &safety, gains, "binaural crossfeed", cap)
    };
    // A measured set after the level rule (the public ones read +12.0 to
    // +17): over the room cap, under its own.
    let measured = [row(12.2)];
    let err = guard(&measured, ConvBoostCap::Room).unwrap_err();
    assert!(err.message.contains("max_boost_db"), "{}", err.message);
    assert!(guard(&measured, ConvBoostCap::Binaural).is_ok());
    // A DC or LF drift fault reads far higher and is still refused.
    let drift = [row(27.0)];
    let err = guard(&drift, ConvBoostCap::Binaural).unwrap_err();
    assert!(
        err.message.contains("binaural_max_boost_db"),
        "{}",
        err.message
    );
}

/// A synthetic measured set: the right ear `ear_gain_db` in level under
/// the left (each ear's two paths identical, so the balance is exact).
fn binaural_test_set(ear_gain_db: f64) -> audivane_dsp_core::binaural::BinauralSet {
    let response = |seed: u64, gain: f64| {
        let mut s = seed | 1;
        (0..64)
            .map(|i| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                let x = ((s >> 11) as f64 / (1u64 << 53) as f64) - 0.5;
                x * gain * (-(i as f64) / 16.0).exp()
            })
            .collect()
    };
    let g = audivane_dsp_core::db_to_lin(ear_gain_db);
    let pos = |az: f64| audivane_dsp_core::binaural::BinauralPosition {
        azimuth_deg: az,
        elevation_deg: 0.0,
        requested_azimuth_deg: az,
        requested_elevation_deg: 0.0,
        distance_deg: 0.0,
        distance_m: 1.4,
    };
    audivane_dsp_core::binaural::BinauralSet {
        irs: [
            response(1, 1.0),
            response(1, g),
            response(1, 1.0),
            response(1, g),
        ],
        sample_rate: 48_000,
        left: pos(30.0),
        right: pos(-30.0),
        source: "test".into(),
        note: None,
    }
}

#[test]
fn a_measured_crossfeeds_ears_are_held_to_the_balance_limits() {
    let safety = audivane_protocol::ipc::ConvolutionSafety::default();
    let cfg = audivane_protocol::CrossfeedConfig {
        enabled: true,
        mode: audivane_protocol::CrossfeedMode::Binaural,
        ..Default::default()
    };
    let mut cache = IrCache::new();
    let chain = test_cfg().chain;
    let guard = |set: &audivane_dsp_core::binaural::BinauralSet, cache: &mut IrCache| {
        binaural_guard(&chain, AbSide::A, &safety, &cfg, set, 48_000, cache)
    };
    // 1 dB: nothing. 4: a warning. 12: refused.
    assert!(
        !guard(&binaural_test_set(-1.0), &mut cache)
            .unwrap()
            .iter()
            .any(|w| w.kind == audivane_protocol::ipc::ConvWarningKind::Balance)
    );
    let warnings = guard(&binaural_test_set(-4.0), &mut cache).unwrap();
    let balance = warnings
        .iter()
        .find(|w| w.kind == audivane_protocol::ipc::ConvWarningKind::Balance)
        .expect("a balance warning");
    assert!((balance.gain_db - 4.0).abs() < 0.1, "{}", balance.gain_db);
    assert!(balance.message.contains("ear"), "{}", balance.message);
    let cfg = audivane_protocol::CrossfeedConfig {
        binaural_right_trim_db: 12.0,
        ..cfg
    };
    let err = binaural_guard(
        &chain,
        AbSide::A,
        &safety,
        &cfg,
        &binaural_test_set(-12.0),
        48_000,
        &mut cache,
    )
    .unwrap_err();
    assert_eq!(err.code, RpcError::INVALID_PARAMS);
    assert!(err.message.contains("louder"), "{}", err.message);
}

#[test]
fn a_measured_crossfeeds_trim_counts_toward_the_width_off_guard() {
    let mut set = binaural_test_set(0.0);
    set.irs = [vec![1.0], vec![0.0], vec![0.0], vec![1.0]];
    let safety = audivane_protocol::ipc::ConvolutionSafety {
        binaural_max_boost_db: 3.0,
        ..Default::default()
    };
    let mut cfg = audivane_protocol::CrossfeedConfig {
        mode: audivane_protocol::CrossfeedMode::Binaural,
        width: 2.0,
        ..Default::default()
    };
    let chain = test_cfg().chain;
    let mut cache = IrCache::new();
    binaural_guard(&chain, AbSide::A, &safety, &cfg, &set, 48_000, &mut cache)
        .expect("the guard measures with width off");
    cfg.binaural_right_trim_db = 6.0;
    let err =
        binaural_guard(&chain, AbSide::A, &safety, &cfg, &set, 48_000, &mut cache).unwrap_err();
    assert_eq!(err.code, RpcError::INVALID_PARAMS);
    assert!(
        err.message.contains("binaural_max_boost_db"),
        "{}",
        err.message
    );
}

#[test]
fn reloading_a_follower_only_calibration_keeps_the_master_chain() {
    use audivane_protocol::harmonics_system;
    use audivane_protocol::ipc::{CalibrationConfig, CalibrationFollower};

    let ir = temp_ir_path("follower-only-room-ir");
    write_reload_test_ir(&ir, 0.5);
    let mut cfg = test_cfg();
    cfg.chain.harmonics = Some(harmonics_system("pp_triode_amp").unwrap().to_config());
    let calibration = CalibrationConfig {
        path: "/filters/room.json".into(),
        label: "Room".into(),
        design_rate_hz: 48_000,
        enabled: true,
        notes: None,
        master: None,
        master_manifest_gain_db: None,
        followers: vec![CalibrationFollower {
            device: "hw:CARD=USB,DEV=1".into(),
            item: ConvolutionConfig {
                name: None,
                enabled: true,
                ir_path: ir.clone(),
                gain_db: 0.0,
                matrix: None,
                calibration: true,
            },
            trim_ms: 0.0,
            manifest_gain_db: None,
            restore: Default::default(),
        }],
    };
    let device = calibration.followers[0].device.clone();
    crate::control::calibration::install(&mut cfg, calibration.clone(), 0.0);
    let mut h = BuilderProcHarness::new(cfg.clone());
    h.state.followers.insert_idle(&device, &cfg, None);
    let negotiated = h.negotiate(48_000, RateRatio::ONE, SinkChoice::Dsp, SampleFormat::S32);
    assert!(negotiated.error.is_none(), "{negotiated:?}");
    assert!(!tone_at(&mut h, 48_000, SinkChoice::Dsp, RateRatio::ONE).silent);
    let swap = h.mirror.requested_swap_seq.load(Ordering::Acquire);

    crate::control::calibration::install(&mut cfg, calibration, 0.0);
    let applied = h
        .state
        .apply_config_at_landing(
            &cfg,
            &h.mirror,
            EngineState::Playing,
            48_000,
            Some(SinkChoice::Dsp),
            None,
            None,
            crate::api::ApplyKind::CalibrationReload,
        )
        .unwrap();
    assert!(!applied.force_reopen);
    assert_eq!(applied.master_generation, None);
    assert_eq!(
        h.mirror.requested_swap_seq.load(Ordering::Acquire),
        swap,
        "a follower-only reload must not replace the master chain"
    );
    assert!(!tone_at(&mut h, 48_000, SinkChoice::Dsp, RateRatio::ONE).silent);
    std::fs::remove_file(&ir).unwrap();
    std::fs::remove_dir(ir.parent().unwrap()).unwrap();
}

pub(super) fn write_reload_test_ir(path: &std::path::Path, value: f32) {
    let mtime = std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok();
    let mut writer = hound::WavWriter::create(
        path,
        hound::WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        },
    )
    .unwrap();
    writer.write_sample(value).unwrap();
    writer.finalize().unwrap();
    if let Some(mtime) = mtime {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
    }
}

#[test]
fn reloading_the_same_calibration_path_replaces_the_audible_ir() {
    let ir = temp_ir_path("reload-room-ir");
    write_reload_test_ir(&ir, 0.5);

    let mut cfg = test_cfg();
    cfg.chain.convolution = vec![ConvolutionConfig {
        name: None,
        enabled: true,
        ir_path: ir.clone(),
        gain_db: 0.0,
        matrix: None,
        calibration: true,
    }];
    let mut h = BuilderProcHarness::new(cfg.clone());
    h.negotiate(48_000, RateRatio::ONE, SinkChoice::Dsp, SampleFormat::S32);
    let before = tone_at(&mut h, 48_000, SinkChoice::Dsp, RateRatio::ONE).peak_db;
    let old_gen = h.proc.active_generation();
    let reload = |h: &mut BuilderProcHarness| {
        h.state
            .apply_config_at_landing(
                &cfg,
                &h.mirror,
                EngineState::Playing,
                48_000,
                Some(SinkChoice::Dsp),
                None,
                None,
                crate::api::ApplyKind::CalibrationReload,
            )
            .unwrap()
    };
    assert_eq!(reload(&mut h).master_generation, None);

    write_reload_test_ir(&ir, 0.25);
    let applied = reload(&mut h);
    assert!(!applied.force_reopen);
    assert_eq!(applied.master_generation, Some(h.state.config_generation));
    // A second reload can reuse the accepted build even before it has landed.
    assert_eq!(reload(&mut h).master_generation, None);

    let after = tone_at(&mut h, 48_000, SinkChoice::Dsp, RateRatio::ONE).peak_db;
    std::fs::remove_file(&ir).unwrap();
    std::fs::remove_dir(ir.parent().unwrap()).unwrap();
    assert!(
        h.proc.active_generation() > old_gen,
        "the reloaded chain did not land"
    );
    assert_eq!(Some(h.proc.active_generation()), applied.master_generation);
    assert!(
        (after - before + 6.0206).abs() < 0.1,
        "{before} dBFS to {after} dBFS"
    );
}

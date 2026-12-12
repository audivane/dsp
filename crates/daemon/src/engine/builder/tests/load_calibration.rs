use super::harness::{BuilderProcHarness, test_cfg};
use crate::engine::*;
use audivane_io_core::driver::EngineAudioProcessor;
use audivane_protocol::{HarmonicsVolumePosition, LoadRef, harmonics_system};
use std::sync::atomic::AtomicU32;

#[test]
fn a_load_edit_holds_the_calibrated_path_until_the_latest_result_or_timeout() {
    const RATE: u32 = 48_000;
    const BLOCK: usize = 480;
    let sink = SinkChoice::Dsp;
    let config = |ohm| {
        let mut cfg = test_cfg();
        let mut h = harmonics_system("tube_output_stage").unwrap().to_config();
        h.enabled = true;
        h.system = Some("tube_output_stage".into());
        h.volume_position = HarmonicsVolumePosition::AfterHarmonics;
        crate::harmonics_test_wiring::load(&mut h).impedance = LoadRef::Resistor { ohm };
        cfg.chain.harmonics = Some(h);
        cfg
    };
    let old_cfg = config(600.0);
    let mut h = BuilderProcHarness::new(old_cfg.clone());
    let measuring = Arc::new(AtomicU32::new(0));
    let release = Arc::new(AtomicU32::new(600));
    let meas = Arc::clone(&measuring);
    let rel = Arc::clone(&release);
    h.state.load_cal = load_cal::LoadCalibrator::new(Arc::new(
        move |c: &audivane_protocol::HarmonicsConfig, _, cancel: &dyn Fn() -> bool| {
            let load = *audivane_dsp_core::harmonics::calibration::path_order(c)
                .last()
                .unwrap();
            let LoadRef::Resistor { ohm } = &c.devices[load].inputs[0].impedance else {
                panic!("expected a resistor");
            };
            let ohm = *ohm as u32;
            meas.store(ohm, Ordering::SeqCst);
            while rel.load(Ordering::SeqCst) != ohm {
                if cancel() {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            match ohm {
                600 => Some(-26.49),
                620 => Some(-26.21),
                630 => None,
                640 => Some(-25.95),
                _ => panic!("unexpected measurement at {ohm} ohm"),
            }
        },
    ));
    let (tx, rx) = std::sync::mpsc::channel();
    h.state.load_cal.set_landed(Arc::new(move || {
        let _ = tx.send(());
    }));
    h.state
        .load_cal
        .share_status(Arc::clone(&h.mirror.load_calibration));
    let land = |h: &mut BuilderProcHarness, ohm| {
        release.store(ohm, Ordering::SeqCst);
        rx.recv_timeout(Duration::from_secs(3))
            .expect("measurement");
        h.state.load_calibrated(&h.mirror, None);
    };
    let apply = |h: &mut BuilderProcHarness, cfg: &EngineConfig| {
        assert!(
            !h.state
                .apply_config(cfg, &h.mirror, EngineState::Playing, RATE, Some(sink), None)
                .unwrap()
        );
    };
    let play = |h: &mut BuilderProcHarness, blocks: usize| {
        let mut out = [0_i32; BLOCK * 2];
        let input: [f32; BLOCK * 2] = std::array::from_fn(|i| {
            0.05 * (std::f32::consts::TAU * (i / 2 % 48) as f32 / 48.0).sin()
        });
        for _ in 0..blocks {
            h.proc.poll_updates(sink, RATE, RateRatio::ONE, true);
            h.proc
                .process_block(sink, &input, &input, &mut out, 2, RateRatio::ONE, RATE, 0);
            while h.recycle_rx.pop().is_ok() {}
        }
        let peak = out.iter().map(|&s| f64::from(s).abs()).fold(0.0, f64::max);
        20.0 * (peak / 2_147_483_648.0).log10()
    };
    let held = |h: &BuilderProcHarness| {
        h.mirror
            .load_calibration_held_generation
            .load(Ordering::Acquire)
    };

    assert!(
        h.negotiate(RATE, RateRatio::ONE, sink, SampleFormat::S32)
            .error
            .is_none()
    );
    land(&mut h, 600);
    let old = play(&mut h, 70);
    let old_generation = h.proc.active_generation();
    apply(&mut h, &config(610.0));
    let started = Instant::now();
    while measuring.load(Ordering::SeqCst) != 610 {
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "610 ohm render never started"
        );
        std::thread::sleep(Duration::from_millis(1));
    }

    apply(&mut h, &config(620.0));
    assert_eq!(held(&h), h.state.publication.config_generation());
    assert!(!h.state.flush_pending_swap(&h.mirror, None));
    let pending = play(&mut h, 20);
    assert_eq!(h.proc.active_generation(), old_generation);
    assert!(
        (pending - old).abs() < 0.1,
        "600 ohm {old:.2} dBFS, waiting for 620 ohm {pending:.2} dBFS"
    );
    assert_eq!(
        *h.mirror.load_calibration.lock().unwrap(),
        [Some((0.0, true)), None]
    );
    land(&mut h, 620);
    assert_eq!(held(&h), 0);
    let new = play(&mut h, 70);
    assert_eq!(
        h.proc.active_generation(),
        h.state.publication.config_generation()
    );
    assert!(
        (new - old).abs() < 0.2,
        "600 ohm {old:.2} dBFS, 620 ohm {new:.2} dBFS"
    );
    eprintln!("600 ohm {old:.2} dBFS, waiting {pending:.2} dBFS, 620 ohm {new:.2} dBFS");

    apply(&mut h, &old_cfg);
    assert_eq!(held(&h), 0, "cached load waited");
    assert!((play(&mut h, 70) - old).abs() < 0.1);
    apply(&mut h, &config(630.0));
    assert_ne!(held(&h), 0);
    land(&mut h, 630);
    assert_eq!(held(&h), 0, "failed result kept the edit waiting");
    assert!(
        play(&mut h, 70) < old - 25.0,
        "a failed result used a correction"
    );

    apply(&mut h, &old_cfg);
    play(&mut h, 70);
    apply(&mut h, &config(640.0));
    assert_ne!(held(&h), 0);
    h.state.publication.expire_load_deadline();
    assert!(h.state.flush_pending_swap(&h.mirror, None));
    assert_eq!(held(&h), 0);
    let timed_out = play(&mut h, 70);
    assert!(timed_out < old - 25.0, "a timed-out path used a correction");
    land(&mut h, 640);
    assert!(
        (play(&mut h, 1) - timed_out).abs() < 0.1,
        "late correction stepped"
    );
    let recovered = play(&mut h, 60);
    assert!(
        (recovered - old).abs() < 0.3,
        "late result: {recovered:.2} dBFS"
    );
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
    h.state.load_cal = load_cal::LoadCalibrator::new(Arc::new(|_, _, _| Some(2.0)));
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
    let seq = h.state.publication.last_swap_seq();
    h.state.load_calibrated(&h.mirror, None);
    assert_eq!(h.state.load_sent[0].1, Some(-2.0));
    assert_eq!(
        h.state.publication.last_swap_seq(),
        seq,
        "a landing rebuilt"
    );
    assert_eq!(
        *h.mirror.load_calibration.lock().unwrap(),
        [Some((-2.0, false)), None]
    );
    h.state.load_calibrated(&h.mirror, None);
    assert_eq!(
        h.state.publication.last_swap_seq(),
        seq,
        "rebuilt for nothing"
    );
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
    h.state.load_cal = load_cal::LoadCalibrator::new(Arc::new(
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

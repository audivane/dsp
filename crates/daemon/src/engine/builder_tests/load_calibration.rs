use super::*;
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
    h.state.load_cal = super::super::load_cal::LoadCalibrator::new(Arc::new(
        move |c: &audivane_protocol::HarmonicsConfig, _, cancel: &dyn Fn() -> bool| {
            let load = *audivane_dsp_core::harmonics_calibration::path_order(c)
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
    assert_eq!(held(&h), h.state.config_generation);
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
    assert_eq!(h.proc.active_generation(), h.state.config_generation);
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
    h.state.pending_publication.as_mut().unwrap().wait_load = Some(Instant::now());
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

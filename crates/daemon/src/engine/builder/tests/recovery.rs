//! Automatic rebuilds after channel or stage-overlap worker panics.

use super::harness::{BuilderProcHarness, eq_profile, temp_engine_dir, test_cfg};
use crate::engine::*;
use audivane_io_core::driver::EngineAudioProcessor;
use audivane_protocol::ConvolutionConfig;

fn render_tone(h: &mut BuilderProcHarness, blocks: usize) -> Vec<i32> {
    const BLOCK: usize = 1024;
    let amp = 10.0_f64.powf(-6.0 / 20.0);
    let step = 2.0 * std::f64::consts::PI * 1000.0 / 48_000.0;
    let mut phase = 0.0_f64;
    let mut pos = 0u64;
    let mut last = vec![0i32; BLOCK * 2];
    for _ in 0..blocks {
        let mut inp = Vec::with_capacity(BLOCK * 2);
        for _ in 0..BLOCK {
            let s = (phase.sin() * amp) as f32;
            inp.push(s);
            inp.push(s);
            phase += step;
        }
        let mut out = vec![0i32; BLOCK * 2];
        h.proc
            .poll_updates(SinkChoice::Dsp, 48_000, RateRatio::ONE, true);
        h.proc.process_block(
            SinkChoice::Dsp,
            &inp,
            &inp,
            &mut out,
            2,
            RateRatio::ONE,
            48_000,
            pos,
        );
        pos += BLOCK as u64;
        last = out;
    }
    while h.recycle_rx.pop().is_ok() {}
    last
}

fn worker_eq_config() -> EngineConfig {
    let mut cfg = test_cfg();
    cfg.channel_workers = true;
    cfg.chain.eq = Some(eq_profile(0.0, 6.0));
    cfg
}

fn open_worker_chain() -> (
    BuilderProcHarness,
    &'static std::sync::Arc<audivane_dsp_core::chain::workers::LanePool>,
) {
    let mut h = BuilderProcHarness::new(worker_eq_config());
    let open = h.negotiate(48_000, RateRatio::ONE, SinkChoice::Dsp, SampleFormat::S32);
    assert!(open.error.is_none(), "{open:?}");
    let pool = workers::master_pool().expect("master worker pool must be started");
    (h, pool)
}

#[test]
fn a_master_worker_panic_rebuilds_the_chain_and_audio_resumes() {
    use std::sync::atomic::Ordering;
    let (mut h, pool) = open_worker_chain();
    let before = render_tone(&mut h, 20);
    assert!(before.iter().any(|&v| v != 0), "no audio before the panic");
    let panics = pool.stats().panics.load(Ordering::Relaxed);
    pool.panic_next(0);
    let dead = render_tone(&mut h, 4);
    assert!(
        dead.iter().all(|&v| v == 0),
        "a panicked lane must silence the chain"
    );
    assert_eq!(pool.stats().panics.load(Ordering::Relaxed), panics + 1);
    let seq = h.state.publication.last_swap_seq();
    h.state.recover_worker_panics(&h.mirror, None);
    assert!(
        h.state.publication.last_swap_seq() > seq,
        "the engine must rebuild the chain after the panic"
    );
    let after = render_tone(&mut h, 40);
    assert!(
        after.iter().any(|&v| v != 0),
        "audio must resume after the automatic rebuild"
    );
    assert!(h.mirror.chain_error().is_none());
}

#[test]
fn repeated_master_worker_panics_stop_retrying_and_report_status() {
    use std::sync::atomic::Ordering;
    let (mut h, pool) = open_worker_chain();
    for attempt in 0..workers::PANIC_REBUILD_LIMIT {
        let _ = render_tone(&mut h, 20);
        let panics = pool.stats().panics.load(Ordering::Relaxed);
        pool.panic_next(0);
        let dead = render_tone(&mut h, 4);
        assert!(dead.iter().all(|&v| v == 0), "attempt {attempt}");
        assert_eq!(
            pool.stats().panics.load(Ordering::Relaxed),
            panics + 1,
            "attempt {attempt}"
        );
        let seq = h.state.publication.last_swap_seq();
        h.state.recover_worker_panics(&h.mirror, None);
        assert_eq!(
            h.state.publication.last_swap_seq(),
            seq + 1,
            "attempt {attempt} should rebuild once"
        );
    }
    let _ = render_tone(&mut h, 20);
    let panics = pool.stats().panics.load(Ordering::Relaxed);
    pool.panic_next(0);
    let _ = render_tone(&mut h, 4);
    assert_eq!(pool.stats().panics.load(Ordering::Relaxed), panics + 1);
    let seq = h.state.publication.last_swap_seq();
    h.state.recover_worker_panics(&h.mirror, None);
    assert_eq!(
        h.state.publication.last_swap_seq(),
        seq,
        "retries must stop after the attempt limit"
    );
    let err = h
        .mirror
        .chain_error()
        .expect("the stopped recovery must be reported in status");
    assert!(err.contains("panicked repeatedly"), "{err}");
}

#[test]
fn a_master_panic_waits_for_a_deferred_publication_and_keeps_its_hold() {
    use super::harness::test_cfg as base_cfg;
    use crate::engine::load_cal::LoadCalibrator;
    use audivane_protocol::{HarmonicsVolumePosition, LoadRef, harmonics_system};
    use std::sync::atomic::AtomicU32;

    const RATE: u32 = 48_000;
    let config = |ohm| {
        let mut cfg = base_cfg();
        cfg.dsp_enabled = true;
        cfg.channel_workers = true;
        cfg.chain.eq = Some(eq_profile(0.0, 6.0));
        let mut h = harmonics_system("tube_output_stage").unwrap().to_config();
        h.enabled = true;
        h.system = Some("tube_output_stage".into());
        h.volume_position = HarmonicsVolumePosition::AfterHarmonics;
        crate::harmonics_test_wiring::load(&mut h).impedance = LoadRef::Resistor { ohm };
        cfg.chain.harmonics = Some(h);
        cfg
    };
    let old_cfg = config(600.0);
    let mut h = BuilderProcHarness::new(old_cfg);
    let measuring = Arc::new(AtomicU32::new(0));
    let release = Arc::new(AtomicU32::new(0));
    let meas = Arc::clone(&measuring);
    let rel = Arc::clone(&release);
    h.state.load_cal = LoadCalibrator::new(Arc::new(
        move |c: &audivane_protocol::HarmonicsConfig, _, cancel: &dyn Fn() -> bool| {
            let load = *audivane_dsp_core::harmonics::calibration::path_order(c)
                .last()
                .unwrap();
            let LoadRef::Resistor { ohm } = &c.devices[load].inputs[0].impedance else {
                panic!("expected a resistor");
            };
            let ohm = *ohm as u32;
            if ohm == 600 {
                return Some(-26.49);
            }
            meas.store(ohm, Ordering::SeqCst);
            while rel.load(Ordering::SeqCst) != ohm {
                if cancel() {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Some(-26.21)
        },
    ));
    let (tx, rx) = std::sync::mpsc::channel();
    h.state.load_cal.set_landed(Arc::new(move || {
        let _ = tx.send(());
    }));
    h.state
        .load_cal
        .share_status(Arc::clone(&h.mirror.load_calibration));
    let open = h.negotiate(RATE, RateRatio::ONE, SinkChoice::Dsp, SampleFormat::S32);
    assert!(open.error.is_none(), "{open:?}");
    rx.recv_timeout(Duration::from_secs(3))
        .expect("600 ohm calibration");
    h.state.load_calibrated(&h.mirror, None);
    let pool = workers::master_pool().expect("master worker pool must be started");
    let before = render_tone(&mut h, 20);
    assert!(before.iter().any(|&v| v != 0), "no audio before the edit");

    assert!(
        !h.state
            .apply_config(
                &config(620.0),
                &h.mirror,
                EngineState::Playing,
                RATE,
                Some(SinkChoice::Dsp),
                None,
            )
            .unwrap()
    );
    let started = Instant::now();
    while measuring.load(Ordering::SeqCst) != 620 {
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "620 ohm render never started"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(h.state.publication.has_deferred_swap());
    let held = h
        .mirror
        .load_calibration_held_generation
        .load(Ordering::Acquire);
    assert_ne!(held, 0, "the load edit must hold the deferred chain");

    let before_panics = pool.stats().panics.load(Ordering::Relaxed);
    pool.panic_next(0);
    let dead = render_tone(&mut h, 4);
    assert!(
        dead.iter().all(|&v| v == 0),
        "a panicked lane must silence the playing chain"
    );
    let panics = pool.stats().panics.load(Ordering::Relaxed);
    assert_eq!(panics, before_panics + 1);
    let seq = h.state.publication.last_swap_seq();
    h.state.recover_worker_panics(&h.mirror, None);
    assert_eq!(
        h.state.publication.last_swap_seq(),
        seq,
        "the deferred chain already replaces the poisoned one"
    );
    assert!(
        h.state.publication.has_deferred_swap(),
        "the deferred publication must not be dropped"
    );
    assert_eq!(
        h.mirror
            .load_calibration_held_generation
            .load(Ordering::Acquire),
        held,
        "the load hold must survive the panic tick"
    );
    assert_eq!(h.state.master_worker_panics_seen, panics);
    release.store(620, Ordering::SeqCst);
}

#[test]
fn a_master_panic_rebuild_falls_back_when_the_full_build_fails() {
    let dir = temp_engine_dir("recovery_fallback_ir");
    let ir = dir.join("ir.wav");
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 48_000,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::create(&ir, spec).unwrap();
    writer.write_sample(1.0_f32).unwrap();
    writer.finalize().unwrap();
    let mut cfg = worker_eq_config();
    cfg.chain.convolution = vec![ConvolutionConfig {
        name: None,
        enabled: true,
        ir_path: ir.clone(),
        gain_db: 0.0,
        matrix: None,
        calibration: false,
        ir_lead: None,
    }];
    let mut h = BuilderProcHarness::new(cfg);
    let open = h.negotiate(48_000, RateRatio::ONE, SinkChoice::Dsp, SampleFormat::S32);
    assert!(open.error.is_none(), "{open:?}");
    let pool = workers::master_pool().expect("master worker pool must be started");
    let before = render_tone(&mut h, 20);
    assert!(before.iter().any(|&v| v != 0), "no audio before the panic");

    std::fs::remove_file(&ir).unwrap();
    h.state.ir_cache.clear();
    let panics = pool.stats().panics.load(Ordering::Relaxed);
    pool.panic_next(0);
    let dead = render_tone(&mut h, 4);
    assert!(
        dead.iter().all(|&v| v == 0),
        "a panicked lane must silence the chain"
    );
    assert_eq!(pool.stats().panics.load(Ordering::Relaxed), panics + 1);
    let seq = h.state.publication.last_swap_seq();
    h.state.recover_worker_panics(&h.mirror, None);
    assert!(
        h.state.publication.last_swap_seq() > seq,
        "the fallback chain must still be published"
    );
    let err = h
        .mirror
        .chain_error()
        .expect("the fallback must be reported in status");
    assert!(err.contains("fallback"), "{err}");
    let after = render_tone(&mut h, 40);
    assert!(
        after.iter().any(|&v| v != 0),
        "audio must resume on the fallback chain"
    );
    std::fs::remove_dir(dir).unwrap();
}

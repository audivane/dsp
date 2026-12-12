//! The builder's master volume: software only, the DAC's mixer is never
//! written.

use super::harness::{BuilderProcHarness, test_cfg};
use crate::engine::*;

#[test]
fn volume_only_fast_path_skips_chain_swap_and_sets_dsp_has_effect() {
    let mut h = BuilderProcHarness::new(test_cfg());
    h.negotiate(
        48_000,
        RateRatio::integer(1),
        SinkChoice::Dsp,
        SampleFormat::S32,
    );
    audivane_io_core::driver::EngineAudioProcessor::poll_updates(
        &mut h.proc,
        SinkChoice::Dsp,
        48_000,
        RateRatio::integer(1),
        false,
    );
    let initial_seq = h.state.publication.last_swap_seq();
    assert!(!h.mirror.dsp_has_effect.load(Ordering::Acquire));

    // A digital -10 dB volume-only update queues no Chain swap, marks
    // dsp_has_effect = true, and keeps built_generation current.
    let mut vol_cfg = test_cfg();
    vol_cfg.volume.volume_db = -10.0;
    vol_cfg.volume.balance_db = -4.0;
    let reopen = h
        .state
        .apply_config(
            &vol_cfg,
            &h.mirror,
            EngineState::Playing,
            48_000,
            Some(SinkChoice::Dsp),
            None,
        )
        .unwrap();
    assert!(!reopen);
    assert_eq!(h.state.publication.last_swap_seq(), initial_seq);
    assert_eq!(
        h.state.publication.built_generation(),
        h.state.publication.config_generation()
    );
    assert!(h.mirror.dsp_has_effect.load(Ordering::Acquire));

    audivane_io_core::driver::EngineAudioProcessor::poll_updates(
        &mut h.proc,
        SinkChoice::Dsp,
        48_000,
        RateRatio::integer(1),
        false,
    );
    // -6 dBFS test sine attenuated by -10 dB digital volume on L -> -16 dBFS.
    let db = h.measure_1khz_peak_db(1);
    assert!(
        (db - (-16.0)).abs() < 0.25,
        "expected -16.0 dBFS with digital volume, got {db:.3}"
    );

    // The Direct path gets the software volume too (-10 dB, balance -4 dB
    // on the right): never louder than asked.
    let mut expected_i32 = Vec::with_capacity(512 * 2);
    for f in 0..512 {
        let l = (((f * 17_389 - 300_000) & 0x007f_ffff) - (1 << 22)) << 8;
        let r = (((-f * 19_001 + 400_000) & 0x007f_ffff) - (1 << 22)) << 8;
        expected_i32.push(l);
        expected_i32.push(r);
    }
    let mut direct_f32 = vec![0.0_f32; 512 * 2];
    i32_to_f32(&expected_i32, &mut direct_f32);
    let mut direct_out = vec![0_i32; 512 * 2];
    audivane_io_core::driver::EngineAudioProcessor::process_block(
        &mut h.proc,
        SinkChoice::Direct,
        &direct_f32,
        &direct_f32,
        &mut direct_out,
        2,
        RateRatio::integer(1),
        48_000,
        0,
    );
    let (gl, gr) = (
        audivane_dsp_core::math::db::db_to_lin(-10.0),
        audivane_dsp_core::math::db::db_to_lin(-14.0),
    );
    for (f, pair) in direct_out.chunks(2).enumerate().skip(480) {
        assert!((f64::from(pair[0]) - f64::from(expected_i32[f * 2]) * gl).abs() <= 1.0);
        assert!((f64::from(pair[1]) - f64::from(expected_i32[f * 2 + 1]) * gr).abs() <= 1.0);
    }
}

/// Peak (dBFS) of one streaming block of a -6 dBFS 1 kHz tone through
/// the processor as it is now, ramps included.
fn one_block_peak_db(h: &mut BuilderProcHarness) -> f64 {
    let n = 1024usize;
    let amp = 10.0_f64.powf(-6.0 / 20.0);
    let step = 2.0 * std::f64::consts::PI * 1000.0 / 48_000.0;
    let inp: Vec<f32> = (0..n)
        .flat_map(|i| {
            let s = ((i as f64 * step).sin() * amp) as f32;
            [s, s]
        })
        .collect();
    let mut out = vec![0_i32; n * 2];
    audivane_io_core::driver::EngineAudioProcessor::poll_updates(
        &mut h.proc,
        SinkChoice::Dsp,
        48_000,
        RateRatio::ONE,
        true,
    );
    audivane_io_core::driver::EngineAudioProcessor::process_block(
        &mut h.proc,
        SinkChoice::Dsp,
        &inp,
        &inp,
        &mut out,
        2,
        RateRatio::ONE,
        48_000,
        0,
    );
    while h.recycle_rx.pop().is_ok() {}
    let peak = out
        .iter()
        .map(|&s| (s as f64).abs() / 2_147_483_648.0)
        .fold(0.0, f64::max);
    20.0 * peak.log10()
}

fn open(h: &mut BuilderProcHarness) {
    h.negotiate(48_000, RateRatio::ONE, SinkChoice::Dsp, SampleFormat::S32);
}

/// The start-up plays at the knob, before and after the first open.
#[test]
fn start_up_plays_at_the_knob() {
    let mut cfg = test_cfg();
    cfg.volume.volume_db = -20.0;
    let mut h = BuilderProcHarness::new(cfg);
    let first = one_block_peak_db(&mut h);
    assert!(first <= -26.0 + 0.05, "{first}");
    open(&mut h);
    for _ in 0..10 {
        let p = one_block_peak_db(&mut h);
        assert!((p - -26.0).abs() < 0.3, "{p}");
    }
}

/// The DAC's playback switch is only read, once per open, and a switch
/// found off shows in status; volume changes never touch the card.
#[test]
fn a_dac_switched_off_shows_in_status_and_is_left_alone() {
    let reads = Arc::new(AtomicU64::new(0));
    let switch = Arc::new(AtomicBool::new(false));
    let mut h = BuilderProcHarness::new(test_cfg());
    let (r, s) = (Arc::clone(&reads), Arc::clone(&switch));
    h.state.hardware_switch = Arc::new(move |_: &str| {
        r.fetch_add(1, Ordering::Relaxed);
        Some(s.load(Ordering::Relaxed))
    });
    open(&mut h);
    assert_eq!(reads.load(Ordering::Relaxed), 1);
    assert!(h.mirror.volume_status().hardware_muted);
    for db in [-30.0, -10.0, 0.0] {
        let mut cfg = test_cfg();
        cfg.volume.volume_db = db;
        h.state
            .apply_config(
                &cfg,
                &h.mirror,
                EngineState::Playing,
                48_000,
                Some(SinkChoice::Dsp),
                None,
            )
            .unwrap();
        assert!(h.mirror.volume_status().hardware_muted);
    }
    assert_eq!(reads.load(Ordering::Relaxed), 1, "read only on open");
    // The user turns it on; the next open sees it.
    switch.store(true, Ordering::Relaxed);
    open(&mut h);
    assert_eq!(reads.load(Ordering::Relaxed), 2);
    assert!(!h.mirror.volume_status().hardware_muted);
}

/// The SET amp with +6 dB of gain.
fn hot_amp(protection: audivane_protocol::AmpProtection) -> EngineConfig {
    let mut cfg = test_cfg();
    let mut h = audivane_protocol::harmonics_system("set_amp")
        .unwrap()
        .to_config();
    h.enabled = true;
    h.amp_gain = audivane_protocol::AmpGain::Plus6;
    h.amp_protection = protection;
    cfg.chain.harmonics = Some(h);
    cfg
}

/// One volume value for everything: status, the level the audio thread
/// plays and the one the followers follow, so a following output keeps
/// its offset to the master at any volume.
#[test]
fn a_follower_keeps_its_offset_to_the_master() {
    use audivane_protocol::ipc::FollowerConfig;
    let device = "hw:CARD=NoSuchSub,DEV=0";
    let mut h = BuilderProcHarness::new(hot_amp(audivane_protocol::AmpProtection::Off));
    open(&mut h);
    let mut cfg = hot_amp(audivane_protocol::AmpProtection::Off);
    cfg.outputs.followers = vec![FollowerConfig {
        follow_volume: true,
        follow_ref_db: Some(0.0),
        volume_db: -3.0,
        ..FollowerConfig::new(device)
    }];
    for db in [0.0, -7.5, -20.0] {
        cfg.volume.volume_db = db;
        h.state
            .apply_config(
                &cfg,
                &h.mirror,
                EngineState::Playing,
                48_000,
                Some(SinkChoice::Dsp),
                None,
            )
            .unwrap();
        let mut generation = 0;
        let m = h
            .state
            .tee
            .shared()
            .master_level
            .read_if_changed(&mut generation)
            .unwrap();
        assert_eq!((m.volume_db, m.knob_db), (db, db));
        assert_eq!(h.mirror.volume_status().volume_db, db);
        let (own, offset) = h.state.followers.controls(device).unwrap().level();
        let heard = crate::engine::follower::heard_level(own, offset, &m).0;
        assert!((heard - (db - 3.0)).abs() < 1e-6, "{db}: {heard}");
    }
}

/// The volume slider's marker: where the playing amp clips, measured in
/// the background with protection off (as the readout measures it), and
/// nothing holds the volume there. With A/B, the selected side's, as a
/// master setting (its level gain counted); none above the ceiling.
#[test]
fn status_shows_where_the_amp_clips_and_leaves_the_volume_alone() {
    let mut h = BuilderProcHarness::new(hot_amp(audivane_protocol::AmpProtection::Off));
    open(&mut h);
    let started = Instant::now();
    let clip = loop {
        if let Some(db) = h.mirror.volume_status().amp_clip_db {
            break db;
        }
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "never measured"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut stage = audivane_protocol::harmonics_system("set_amp")
        .unwrap()
        .to_config();
    stage.enabled = true;
    stage.amp_gain = audivane_protocol::AmpGain::Plus6;
    let readout = audivane_dsp_core::harmonics::Harmonics::try_new(&stage, 48_000.0, 1)
        .unwrap()
        .measure_amp_clip_db()
        .unwrap();
    assert!((clip - readout).abs() < 1e-9, "{clip} vs {readout}");
    assert!(clip < -3.0, "{clip}");
    // Informational only: the volume goes past it.
    let mut cfg = hot_amp(audivane_protocol::AmpProtection::Off);
    cfg.volume.volume_db = 0.0;
    h.state
        .apply_config(
            &cfg,
            &h.mirror,
            EngineState::Playing,
            48_000,
            Some(SinkChoice::Dsp),
            None,
        )
        .unwrap();
    let st = h.mirror.volume_status();
    assert_eq!((st.volume_db, st.max_db), (0.0, 0.0));

    // With A/B, the tick is the selected side's master setting: A is cut
    // 3 dB at its volume point (B plus 3 dB matches it), so its amp clips
    // 3 dB higher on the master.
    let mut ab_cfg = cfg.clone();
    let mut plain = cfg.chain.clone();
    plain.harmonics = None;
    ab_cfg.ab = Some(audivane_protocol::ipc::AbConfig {
        level: audivane_protocol::ipc::LevelMatch::Manual { offset_db: 3.0 },
        ..audivane_protocol::ipc::AbConfig::chain(plain)
    });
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
            .unwrap();
    };
    apply(&mut h, &ab_cfg);
    let started = Instant::now();
    let on_a = loop {
        if let Some(db) = h.mirror.volume_status().amp_clip_db {
            break db;
        }
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "never measured"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!((on_a - (clip + 3.0)).abs() < 1e-9, "{on_a} vs {clip}");
    // B has no amp: no tick. (The gains are read first: `set_ab` takes
    // their lock.)
    let gains = *h.mirror.ab_gains.lock().unwrap();
    h.mirror.set_ab(true, AbSide::B, gains);
    assert_eq!(h.mirror.volume_status().amp_clip_db, None);
    h.mirror.set_ab(true, AbSide::A, gains);
    // A ceiling under the point: the slider never gets there, no tick.
    ab_cfg.volume.max_volume_db = Some(on_a - 1.0);
    ab_cfg.volume.volume_db = on_a - 1.0;
    apply(&mut h, &ab_cfg);
    assert_eq!(h.mirror.volume_status().amp_clip_db, None);
    ab_cfg.volume.max_volume_db = Some(on_a + 1.0);
    apply(&mut h, &ab_cfg);
    assert_eq!(h.mirror.volume_status().amp_clip_db, Some(on_a));
}

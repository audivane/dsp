use super::*;

#[test]
fn rectified_set_spectrum_follows_its_load_with_the_output_filter_off() {
    use crate::harmonics::fitted_system;
    use audivane_protocol::{ImpedanceCurve, ImpedancePoint, LoadRef};

    let speaker = fitted_system("set_amp_cathode_bias");
    let mut resistor = speaker.clone();
    let stage = resistor.output_stage.as_mut().unwrap();
    assert!(!stage.enabled);
    stage.load = Some(LoadRef::Curve(ImpedanceCurve {
        name: "8 ohm resistor".into(),
        points: [20.0, 1000.0, 20_000.0]
            .map(|hz| ImpedancePoint {
                hz,
                ohm: 8.0,
                deg: Some(0.0),
            })
            .to_vec(),
    }));
    let gain = |config| {
        spectrum(config, 48_000.0, 20.0, 0.0, &[], WORD)
            .unwrap()
            .lines[0]
            .gain_db
    };
    let loaded = gain(&speaker);
    assert!(gain(&resistor) > loaded + 0.5);
    assert_eq!(gain(&speaker), loaded);
}
use audivane_protocol::DitherKind;

const WORD: HarmonicsSpectrumWord = HarmonicsSpectrumWord {
    bits: 24,
    dither: DitherKind::Tpdf,
    source_bits: None,
    source_rate_hz: None,
};

#[test]
fn slow_wired_flux_shelf_does_not_measure_a_startup_harmonic() {
    let flux = audivane_protocol::FluxLayer {
        enabled: true,
        preset: None,
        corner_hz: 10.0,
        max_boost_db: 30.0,
        target_h3_db: -30.0,
        calibration_hz: 40.0,
        calibration_level_db: 0.0,
        transformer: None,
        follow_output: None,
        calibration_thd: false,
    };
    let mut config = audivane_protocol::harmonics_system("class_d_amp")
        .unwrap()
        .to_config();
    for device in &mut config.devices {
        if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind {
            let fit = amp.approximation.as_mut().unwrap();
            fit.layers = vec![HarmonicsLayer::Flux(flux.clone())];
            fit.circuit_fit = None;
        }
    }
    let mut last_mode = None;
    for word in [
        WORD,
        HarmonicsSpectrumWord {
            bits: 32,
            dither: DitherKind::None,
            ..WORD
        },
    ] {
        let s = wiring_spectrum(&config, 192_000.0, 23.0, -6.0, &[], word).unwrap();
        let line = &s.lines[0];
        // The layer is odd-symmetric on a steady sine. The unsettled
        // shelf previously put an H2 at -82 dBr.
        assert!(line.peaks.iter().all(|p| p.order != 2), "{:?}", line.peaks);
        assert!((-41.0..-39.0).contains(&line.thd_db), "{}", line.thd_db);
        if let Some(mode) = last_mode {
            assert_eq!(line.windowed, mode);
        }
        last_mode = Some(line.windowed);
    }
}

#[test]
fn the_tail_can_force_tapering_on_an_otherwise_exact_trace() {
    let rate = 192_000.0;
    let plan = Plan::at(rate, 551.0, -17.0, false);
    let mut signal = plan.signal(0);
    assert!(!analyse(&signal, rate, plan, false).windowed);
    signal[plan.n] += 1e-8;
    assert!(analyse(&signal, rate, plan, false).windowed);
}

#[test]
fn taper_removes_dc_and_keeps_a_narrow_peak() {
    let rate = 192_000.0;
    let plan = Plan::at(rate, 551.0, -17.0, false);
    let bin_hz = rate / plan.n as f64;
    assert!((bin_hz - 0.732_421_875).abs() < 1e-9);
    let out: Vec<_> = plan.signal(0).iter().map(|&x| x + 0.5).collect();
    let raw = analyse(&out, rate, plan, true);
    // A DC offset would otherwise put its main lobe in bins 1 to 6.
    for &power in &raw.bins[1..BH7.len()] {
        assert!(power < 1e-24, "{power}");
    }
    assert_eq!(raw.bins[plan.bin], 1.0);
    assert!(raw.bins[plan.bin + 1] > 0.1);
    assert!(raw.bins[plan.bin + 6] > 1e-10);
    for offset in [7, 8, 9] {
        assert!(raw.bins[plan.bin - offset] < 1e-28);
        assert!(raw.bins[plan.bin + offset] < 1e-28);
    }
    let line = finish(&raw, HarmonicsSpectrumTrace::Stage, rate, plan, &WORD);
    assert_eq!(line.levels_db.len(), SPECTRUM_POINTS);
    assert_eq!(line.levels_lo_db.len(), SPECTRUM_POINTS);
    assert_eq!(
        line.levels_db
            .iter()
            .copied()
            .fold(f32::NEG_INFINITY, f32::max),
        0.0
    );
    assert!(
        line.levels_db
            .iter()
            .zip(&line.levels_lo_db)
            .all(|(hi, lo)| lo <= hi)
    );
}

#[test]
fn range_bins_are_the_plotted_bins_they_come_from() {
    // A 12-bit word puts the noise well above the window's sidelobes,
    // so the draw shows in every bin.
    let (rate, word) = (192_000.0, HarmonicsSpectrumWord { bits: 12, ..WORD });
    let plan = Plan::at(rate, 551.0, -17.0, false);
    let raw = analyse(&plan.signal(0), rate, plan, true);
    let floor = noise_floor(&raw, rate, plan, &word);
    let mut rng = Rng(NOISE_SEED);
    let full: Vec<f64> = (0..raw.bins.len())
        .map(|j| bin_db(&raw, j, floor(j) * rng.averaged_power()))
        .collect();
    let (first, count) = range_bins([500.0, 620.0], rate, plan.n).unwrap();
    assert_eq!((first, count), (683, 164));
    let range = range_db(&raw, first, count, &floor);
    for (i, &db) in range.iter().enumerate() {
        assert!((f64::from(db) - full[first + i]).abs() <= 0.005);
    }
    // Zoomed out, each point is the top of the same bins.
    let line = finish(&raw, HarmonicsSpectrumTrace::Stage, rate, plan, &word);
    let freqs = plot_freqs(rate);
    let ratio = (freqs[1] / freqs[0]).sqrt();
    let bin_hz = rate / plan.n as f64;
    let i = freqs.iter().position(|&f| f > 560.0).unwrap();
    let lo = ((freqs[i] / ratio) / bin_hz).ceil() as usize;
    let hi = ((freqs[i] * ratio) / bin_hz).ceil() as usize;
    let top = range[lo - first..hi - first]
        .iter()
        .copied()
        .fold(f32::MIN, f32::max);
    assert_eq!(line.levels_db[i], top);
    assert_eq!(
        range_bins([0.0, rate], rate, plan.n).unwrap(),
        (1, MAX_RANGE_BINS)
    );
}

#[test]
fn floor_scales_with_bin_width_and_taper_bandwidth() {
    let rate = 192_000.0;
    let fine = Plan::at(rate, 551.0, -17.0, false);
    let coarse = Plan {
        n: fine.n / 16,
        bin: 47,
        freq: 47.0 * rate / (fine.n / 16) as f64,
        ..fine
    };
    let measure = |plan: Plan, windowed| {
        let raw = analyse(&plan.signal(0), rate, plan, windowed);
        finish(&raw, HarmonicsSpectrumTrace::Stage, rate, plan, &WORD)
    };
    let short = measure(coarse, false);
    let long = measure(fine, true);
    // The word's total noise is independent of n; 16 times as many bins
    // divide the power by 16, then the window adds its 2.6319-bin bandwidth.
    let change = 10.0 * (2.6319_f64 / 16.0).log10();
    assert!((long.floor_db - short.floor_db - change).abs() < 0.001);
    assert!((long.thd_n_db - short.thd_n_db).abs() < 1e-10);
}

#[test]
fn mixed_traces_keep_their_plot_modes_at_other_levels_and_words() {
    let mut cfg = HarmonicsAnalysisConfig {
        dc_block: false,
        ..HarmonicsAnalysisConfig::default()
    };
    let mut dynamic = cfg.layers[0].clone();
    let HarmonicsLayer::Chebyshev(curve) = &mut dynamic else {
        unreachable!()
    };
    curve.sag = Some(audivane_protocol::HarmonicsSag::default());
    cfg.layers.push(dynamic);

    let traces = [
        HarmonicsSpectrumTrace::Layer { layer: 0 },
        HarmonicsSpectrumTrace::Stage,
    ];
    let mut last_freq = None;
    for (level, bits) in [(-17.0, 24), (-17.0, 32), (-30.0, 24), (-30.0, 32)] {
        let result = spectrum(
            &cfg,
            192_000.0,
            551.0,
            level,
            &traces,
            HarmonicsSpectrumWord { bits, ..WORD },
        )
        .unwrap();
        let exact = &result.lines[0];
        let tapered = &result.lines[1];
        assert!(!exact.windowed);
        assert!(tapered.windowed);
        if let Some((freq, bin)) = last_freq {
            assert_eq!((result.freq_hz, result.bin_hz), (freq, bin));
        }
        last_freq = Some((result.freq_hz, result.bin_hz));
        let mean = tapered.wave.iter().sum::<f32>() / WAVE_POINTS as f32;
        assert!(mean.abs() > 1e-6, "{mean}");
        for (&freq, &db) in result.freqs_hz.iter().zip(&tapered.levels_db) {
            if (10.0..80.0).contains(&freq) {
                assert!(db < -145.0, "{db} dBr at {freq} Hz");
            }
        }
    }
}

#[test]
fn tape_plan_limits_typical_frames_but_keeps_low_tones_coherent() {
    let rate = 192_000.0;
    let tape = Plan::at(rate, 551.0, -20.0, true);
    assert_eq!(tape.n, 1 << 17);
    assert!(tape.n as f64 / rate < TAPE_FRAME_S);
    let low = Plan::at(rate, MIN_TONE_HZ, -20.0, true);
    assert_eq!(low.n, Plan::at(rate, MIN_TONE_HZ, -20.0, false).n);
    let high = MAX_TONE_FRACTION * rate;
    for (requested, plan) in [
        (MIN_TONE_HZ, low),
        (high, Plan::at(rate, high, -20.0, true)),
    ] {
        assert_eq!(plan.bin % 2, 1);
        assert!((plan.freq - requested).abs() <= rate / plan.n as f64);
        assert_eq!(plan.bin_of(1) as f64 * rate / plan.n as f64, plan.freq);
    }
}

#[test]
fn chebyshev_peaks_match_the_readout() {
    let rate = 96_000.0;
    let cfg = HarmonicsAnalysisConfig::from_preset("se_triode_high_mu").unwrap();
    let s = spectrum(&cfg, rate, 1_000.0, 0.0, &[], WORD).unwrap();
    let r = crate::harmonics::readout(&cfg, rate, false).unwrap();
    let line = &s.lines[0];
    // The readout's 1 kHz 0 dBFS point (the spectrum's tone is a few Hz
    // off 1 kHz; the curve is flat, so the levels match).
    let pt = &r.points[0];
    for k in 2..=5 {
        let peak = line.peaks.iter().find(|p| p.order == k).unwrap();
        assert!(!peak.aliased);
        assert!((peak.freq_hz - k as f64 * s.freq_hz).abs() < 1e-6);
        assert!(
            (peak.level_db - pt.harmonics_db[k as usize - 2]).abs() < 0.01,
            "H{k}: {} vs {}",
            peak.level_db,
            pt.harmonics_db[k as usize - 2]
        );
    }
    assert!((line.thd_db - pt.thd_db).abs() < 0.01);
    assert!((line.gain_db - pt.gain_db).abs() < 0.01);
    // Below the 24-bit floor nothing is lost: THD+N is at least THD.
    assert!(line.thd_n_db >= line.thd_db - 0.01);
    assert!(line.floor_db < -150.0 && line.floor_db > -220.0);
    // The plot peaks at the fundamental (0 dBr) and at H2.
    let at = |f: f64| {
        let i = s.freqs_hz.iter().position(|&x| f64::from(x) >= f).unwrap();
        line.levels_db[i - 1].max(line.levels_db[i])
    };
    assert!(at(s.freq_hz).abs() < 0.1);
    assert!((f64::from(at(2.0 * s.freq_hz)) - pt.harmonics_db[0]).abs() < 0.5);
    assert_eq!(line.wave.len(), WAVE_POINTS);
}

#[test]
fn the_noise_band_sits_on_the_floor_and_holds_still() {
    let rate = 96_000.0;
    let cfg = HarmonicsAnalysisConfig::from_preset("se_triode_high_mu").unwrap();
    let s = spectrum(&cfg, rate, 1_000.0, -20.0, &[], WORD).unwrap();
    let line = &s.lines[0];
    assert_eq!(line.levels_lo_db.len(), line.levels_db.len());
    assert!(
        line.levels_db
            .iter()
            .zip(&line.levels_lo_db)
            .all(|(hi, lo)| lo <= hi)
    );
    // Between the low orders, 1.3-1.7 kHz: the band straddles the
    // floor (H2 sits well above it).
    let (mut hi, mut lo) = (f32::NEG_INFINITY, f32::INFINITY);
    for (i, &f) in s.freqs_hz.iter().enumerate() {
        if (1_300.0..1_700.0).contains(&f) {
            hi = hi.max(line.levels_db[i]);
            lo = lo.min(line.levels_lo_db[i]);
        }
    }
    let floor = line.floor_db as f32;
    assert!(hi > floor && hi < floor + 8.0, "{hi} vs {floor}");
    assert!(lo < floor && lo > floor - 15.0, "{lo} vs {floor}");
    // The same draw every call.
    assert_eq!(spectrum(&cfg, rate, 1_000.0, -20.0, &[], WORD).unwrap(), s);
}

#[test]
fn a_known_source_word_raises_the_floor() {
    let rate = 48_000.0;
    let cfg = HarmonicsAnalysisConfig::from_preset("se_triode_high_mu").unwrap();
    let at = |source_bits| {
        let word = HarmonicsSpectrumWord {
            source_bits,
            ..WORD
        };
        spectrum(&cfg, rate, 1_000.0, 0.0, &[], word).unwrap()
    };
    let (none, cd) = (at(None), at(Some(16)));
    // A 16-bit TPDF word is 93.3 dB under a full-scale sine; per bin
    // that is 10 log10(2 / n) lower (n = rate / bin_hz).
    let want = -93.3 + 10.0 * (2.0 * cd.bin_hz / rate).log10();
    let (none, cd) = (&none.lines[0], &cd.lines[0]);
    assert!(
        (cd.floor_db - want).abs() < 0.2,
        "{} vs {want}",
        cd.floor_db
    );
    assert!(none.floor_db < cd.floor_db - 40.0);
    assert!(cd.thd_n_db > none.thd_n_db);
    // The peaks are the stage's, whatever the source.
    assert_eq!(cd.peaks, none.peaks);
}

#[test]
fn an_upsampled_source_keeps_its_noise_in_its_band() {
    let rate = 96_000.0;
    let cfg = HarmonicsAnalysisConfig::from_preset("se_triode_high_mu").unwrap();
    let at = |source_rate_hz| {
        let word = HarmonicsSpectrumWord {
            source_bits: Some(16),
            source_rate_hz,
            ..WORD
        };
        spectrum(&cfg, rate, 1_000.0, 0.0, &[], word)
            .unwrap()
            .lines
            .remove(0)
    };
    let (wide, cd) = (at(None), at(Some(44_100)));
    // The same power in 22.05 kHz instead of 48: denser by 10 log10(48 / 22.05).
    let denser = 10.0 * (48_000.0f64 / 22_050.0).log10();
    assert!((cd.floor_db - wide.floor_db - denser).abs() < 0.05);
    // 20 Hz-20 kHz holds 90.6 % of the source's noise instead of 41.6 %
    // (the source's share: THD+N less that without it).
    let plain = spectrum(&cfg, rate, 1_000.0, 0.0, &[], WORD)
        .unwrap()
        .lines
        .remove(0);
    let share = |l: &HarmonicsSpectrumLine| {
        10f64.powf(l.thd_n_db / 10.0) - 10f64.powf(plain.thd_n_db / 10.0)
    };
    let ratio = share(&cd) / share(&wide);
    let want = (19_980.0 / 22_050.0) / (19_980.0 / 48_000.0);
    assert!((ratio / want - 1.0).abs() < 0.02, "{ratio} vs {want}");
    // Above 22.05 kHz only the 24-bit output word is left.
    let s = spectrum(&cfg, rate, 1_000.0, 0.0, &[], WORD).unwrap();
    let top = |line: &HarmonicsSpectrumLine| {
        s.freqs_hz
            .iter()
            .zip(&line.levels_db)
            .filter(|(f, _)| (30_000.0..40_000.0).contains(*f))
            .map(|(_, &db)| db)
            .fold(f32::NEG_INFINITY, f32::max)
    };
    assert!(top(&cd) < top(&s.lines[0]) + 1.0);
}

#[test]
fn a_coherent_order_stays_on_its_one_point() {
    // 25 Hz at 48 kHz: the points are far denser than the bins, so the
    // fundamental's bin lands on one point and its neighbours show only
    // the noise between bins.
    let cfg = HarmonicsAnalysisConfig::from_preset("se_triode_high_mu").unwrap();
    let s = spectrum(&cfg, 48_000.0, 25.0, -20.0, &[], WORD).unwrap();
    let line = &s.lines[0];
    assert!(!line.windowed);
    let i = s
        .freqs_hz
        .iter()
        .position(|&f| f64::from(f) >= s.freq_hz / (s.freqs_hz[1] / s.freqs_hz[0]).sqrt() as f64)
        .unwrap();
    let peak = (i.saturating_sub(1)..=i + 1)
        .map(|k| line.levels_db[k])
        .fold(f32::NEG_INFINITY, f32::max);
    assert!(peak.abs() < 0.1, "{peak}");
    for k in [i.saturating_sub(4), i + 4] {
        assert!(
            line.levels_db[k] < line.floor_db as f32 + 15.0,
            "{} at {}",
            line.levels_db[k],
            s.freqs_hz[k]
        );
    }
}

#[test]
fn the_after_trace_is_what_the_next_layer_receives() {
    // set_amp referenced at -20 dB, turned up to -5: the power triode
    // holds at its edge and caps the transformer. The trace up to the
    // transformer keeps that cap and the power stage's load, so it reads
    // what the layers play.
    let rate = 96_000.0;
    let mut cfg = crate::harmonics::fitted_system("set_amp");
    cfg.drive_follows_volume = Some(audivane_protocol::DriveFollow::new(-20.0));
    let cfg = crate::harmonics::at_volume(&cfg, -5.0);
    let last = cfg.layers.len() as u32 - 1;
    let word = HarmonicsSpectrumWord {
        bits: 32,
        dither: DitherKind::None,
        source_bits: None,
        source_rate_hz: None,
    };
    let trace = HarmonicsSpectrumTrace::After { layer: last };
    let s = spectrum(&cfg, rate, 34.5, 0.0, std::slice::from_ref(&trace), word).unwrap();
    let h3 = |line: &HarmonicsSpectrumLine| {
        line.peaks
            .iter()
            .find(|p| p.order == 3 && !p.aliased)
            .unwrap()
            .level_db
    };
    let traced = h3(&s.lines[0]);
    // Playback's layers on the exact coherent tone `spectrum` measured
    // (`s.freq_hz` sits on the steep skirt of `ported_2way_8`'s 32 Hz port
    // resonance, so using `plan.n` and `s.freq_hz` matches both frequency
    // and integer-cycle coherence).
    let n = Plan::at(rate, 34.5, 0.0, false).n;
    let phase = |i: usize| 2.0 * PI * s.freq_hz * i as f64 / rate;
    let mut x: Vec<f64> = (0..3 * n).map(|i| phase(i).cos()).collect();
    Harmonics::try_analysis(&cfg, rate, 1)
        .unwrap()
        .process_layers(&mut [&mut x]);
    let mag = |k: f64| {
        let (a, b) = x[2 * n..]
            .iter()
            .enumerate()
            .fold((0.0, 0.0), |(a, b), (i, y)| {
                let (sin, cos) = (k * phase(i)).sin_cos();
                (a + y * cos, b + y * sin)
            });
        a.hypot(b)
    };
    let played = 20.0 * (mag(3.0) / mag(1.0)).log10();
    assert!(
        (traced - played).abs() < 0.05,
        "trace {traced} vs playback {played}"
    );
    // The cap carries over to the trace's config.
    let (traced_cfg, through) = trace_config(&cfg, trace).unwrap();
    assert!(!through);
    let offset = |c: &HarmonicsAnalysisConfig| {
        let r = crate::harmonics::drive_readout(c).unwrap();
        r.layers.iter().find(|l| l.layer == last).unwrap().offset_db
    };
    assert_eq!(offset(&traced_cfg), offset(&cfg));
}

fn driven_tube(drive_db: f64) -> HarmonicsAnalysisConfig {
    let mut cfg = HarmonicsAnalysisConfig::from_preset("se_triode_high_mu").unwrap();
    if let audivane_protocol::HarmonicsLayer::Chebyshev(c) = &mut cfg.layers[0] {
        c.drive_db = drive_db;
    }
    cfg.drive_follows_volume = Some(audivane_protocol::DriveFollow::new(-20.0));
    cfg
}

#[test]
fn the_spectrum_cache_keys_on_applied_drive_and_layer_membership() {
    let tube = driven_tube(-12.0);
    let mut tape_held = driven_tube(-6.0);
    tape_held.layers.insert(
        0,
        HarmonicsAnalysisConfig::from_preset("tape_master")
            .unwrap()
            .layers[0]
            .clone(),
    );
    let mut tape_driven = tape_held.clone();
    tape_driven.volume_position = Some(VolumePosition { first_following: 0 });
    let cases = [
        (&tube, -26.0, 2),
        (&tube, -14.0, 2),
        (&tape_held, -10.0, 3),
        (&tape_driven, -10.0, 3),
    ];
    let measure = |(cfg, volume, order)| {
        let c = crate::harmonics::at_volume(cfg, volume);
        spectrum(&c, 96_000.0, 1_000.0, 0.0, &[], WORD)
            .unwrap()
            .lines[0]
            .peaks
            .iter()
            .find(|p| p.order == order)
            .unwrap()
            .level_db
    };
    let [quiet, loud, held_h3, driven_h3] = cases.map(measure);
    assert!((loud - quiet - 12.0).abs() < 0.5, "{quiet} -> {loud}");
    assert!(
        (held_h3 - driven_h3).abs() > 1.0,
        "{held_h3} vs {driven_h3}"
    );
    assert_eq!(cases.map(measure), [quiet, loud, held_h3, driven_h3]);
}

#[test]
fn a_layer_trace_keeps_its_place_relative_to_the_volume() {
    // tape_then_tubes at a -10 dB volume: its home amp and core sit
    // after the control, so the amp's isolated trace runs at the shared
    // +6 dB, not at 0 (a nonzero position kept on the reindexed single
    // layer would read as "the control after the stage").
    let rate = 96_000.0;
    let mut cfg = crate::harmonics::fitted_system("tape_then_tubes");
    cfg.drive_follows_volume = Some(audivane_protocol::DriveFollow::new(-20.0));
    let cfg = crate::harmonics::at_volume(&cfg, -10.0);
    let trace = HarmonicsSpectrumTrace::Layer { layer: 1 };
    let (traced, through) = trace_config(&cfg, trace).unwrap();
    assert!(!through);
    let trace_offset = crate::harmonics::drive_readout(&traced).unwrap().layers[0].offset_db;
    let full = crate::harmonics::drive_readout(&cfg).unwrap();
    assert!((trace_offset - full.layers[0].offset_db).abs() > 1.0);
    assert!((trace_offset - full.layers[1].offset_db).abs() < 1e-9);
    // The same layer with the control ahead of it: identical lines.
    let mut ahead = traced.clone();
    ahead.volume_position = Some(VolumePosition { first_following: 0 });
    let h2 = |c: &HarmonicsAnalysisConfig| {
        spectrum(
            c,
            rate,
            1_000.0,
            0.0,
            &[HarmonicsSpectrumTrace::Stage],
            WORD,
        )
        .unwrap()
        .lines[0]
            .peaks
            .iter()
            .find(|p| p.order == 2)
            .unwrap()
            .level_db
    };
    // The old reading (control after the stage) is a different line.
    let mut after = traced.clone();
    after.volume_position = Some(VolumePosition { first_following: 1 });
    let (traced, ahead, after) = (h2(&traced), h2(&ahead), h2(&after));
    assert!((traced - ahead).abs() < 0.01, "{traced} vs {ahead}");
    assert!((traced - after).abs() > 1.0, "{traced} vs {after}");
}

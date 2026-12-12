//! The harmonics output stage inside the stage and the chain: the live tap
//! reads the loaded graph output, the readouts include it in closed form as a
//! simulation of the whole stage measures it, and the peak bound holds.

use crate::common::harmonics_wiring as wiring;

use audivane_dsp_core::Stage;
use audivane_dsp_core::chain::{Chain, ChainSpec};
use audivane_dsp_core::harmonics::{self, Harmonics, HarmonicsAnalysisConfig};
use audivane_protocol::output_stage::{ImpedanceCurve, ImpedancePoint, LoadRef};
use audivane_protocol::{ChainConfig, OutputResonance, OutputStage};
use std::f64::consts::TAU;

type C = audivane_dsp_core::Complex64;

/// A parallel RLC peak: `R = peak`, `L = R / (ω0 Q)`, `C = 1 / (ω0² L)`.
fn par_rlc(s: C, f0: f64, peak: f64, q: f64) -> C {
    let w0 = TAU * f0;
    let l = peak / (w0 * q);
    let c = 1.0 / (w0 * w0 * l);
    1.0 / (1.0 / peak + 1.0 / (s * l) + s * c)
}

/// The ported 2-way of the reference numbers, as a curve with phase.
fn ported() -> LoadRef {
    let points = (0..240)
        .map(|i| {
            let hz = 10.0 * 10f64.powf(4.0 * f64::from(i) / 239.0);
            let s = C::new(0.0, TAU * hz);
            let z = 5.8
                + s * 0.15e-3
                + 1.0 / (1.0 / (s * 0.6e-3) + 1.0 / 6.0)
                + par_rlc(s, 32.0, 14.0, 3.0)
                + par_rlc(s, 95.0, 26.0, 2.5)
                + par_rlc(s, 2_200.0, 6.0, 1.2);
            ImpedancePoint {
                hz,
                ohm: z.norm(),
                deg: Some(z.arg().to_degrees()),
            }
        })
        .collect();
    LoadRef::Curve(ImpedanceCurve {
        name: "ported".into(),
        points,
    })
}

fn output_stage() -> OutputStage {
    OutputStage {
        feedback: None,
        enabled: true,
        preset: None,
        source_ohm: 3.0,
        nominal_ohm: 8.0,
        low_hz: Some(15.0),
        high: Some(OutputResonance {
            hz: 40_000.0,
            q: 0.7,
        }),
        load: Some(ported()),
    }
}

fn layers(ids: &[&str]) -> HarmonicsAnalysisConfig {
    HarmonicsAnalysisConfig {
        enabled: true,
        layers: ids
            .iter()
            .map(|id| HarmonicsAnalysisConfig::from_preset(id).unwrap().layers[0].clone())
            .collect(),
        ..Default::default()
    }
}

fn with_output(mut c: HarmonicsAnalysisConfig) -> HarmonicsAnalysisConfig {
    c.output_stage = Some(output_stage());
    c
}

#[test]
fn the_live_tap_follows_the_loaded_output() {
    let rate = 96_000;
    let chain = |h: HarmonicsAnalysisConfig| {
        let mut config = ChainConfig::neutral();
        config.harmonics = Some(wiring::fitted(h));
        config.output.bits = 32;
        config.output.dither = audivane_protocol::DitherKind::None;
        let mut c = Chain::new(ChainSpec {
            config,
            sample_rate: rate,
            channels: 2,
            max_block: 1024,
            irs: None,
        });
        c.set_harmonics_tap(true);
        c
    };
    let mut plain = chain(layers(&["triode"]));
    let mut loaded = chain(with_output(layers(&["triode"])));
    let signal: Vec<f32> = (0..1024)
        .map(|i| (0.7 * (TAU * 220.0 * i as f64 / f64::from(rate)).sin()) as f32)
        .collect();
    let input: Vec<_> = signal.iter().flat_map(|&x| [x, x]).collect();
    let mut dry_pcm = [0; 2048];
    let mut wet_pcm = [0; 2048];
    plain.process_f32(&input, &mut dry_pcm);
    loaded.process_f32(&input, &mut wet_pcm);
    let dry = plain.harmonics_tap().unwrap();
    let wet = loaded.harmonics_tap().unwrap();
    assert_eq!(dry.input, wet.input);
    assert_eq!(wet.input, signal);
    assert!(
        dry.output
            .iter()
            .zip(wet.output)
            .any(|(a, b)| (a - b).abs() > 1e-3),
        "the output network must be audible in the tap"
    );
    for (tap, pcm) in [(dry.output, dry_pcm), (wet.output, wet_pcm)] {
        for (&sample, stereo) in tap.iter().zip(pcm.as_chunks::<2>().0) {
            assert_eq!(stereo[0], stereo[1]);
            let rendered = (f64::from(stereo[0]) / 2f64.powi(31)) as f32;
            assert!((rendered - sample).abs() <= f32::EPSILON);
        }
    }
}

/// Complex amplitudes of `k f` over `n` samples of `y` (coherent).
fn dft(y: &[f64], w: f64, k: usize) -> C {
    let mut acc = C::new(0.0, 0.0);
    for (i, &v) in y.iter().enumerate() {
        acc += C::from_polar(v, -w * k as f64 * i as f64);
    }
    acc * 2.0 / y.len() as f64
}

#[test]
fn readout_harmonics_include_the_output_stage_as_a_simulation_does() {
    let rate = 96_000.0;
    {
        let cfg = with_output(layers(&["triode", "pentode"]));
        let readout = harmonics::readout(&cfg, rate, false).unwrap();
        let os = readout
            .output_stage
            .as_ref()
            .expect("an output stage readout");
        assert!(os.fit_error_db <= 0.05 && os.fit_error_deg <= 1.0, "{os:?}");
        let plain = layers(&["triode", "pentode"]);
        let plain = harmonics::readout(&plain, rate, false).unwrap();
        for p in &readout.points {
            // Simulate the whole stage on the tone (settled), whole periods.
            let mut stage = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
            let period = (rate / p.freq_hz).round() as usize;
            let measure = period * (rate as usize / 4 / period).max(1);
            let settle = 6 * rate as usize;
            let amp = 10f64.powf(p.input_dbfs / 20.0);
            let w = TAU / period as f64;
            let mut x: Vec<f64> = (0..settle + measure)
                .map(|i| amp * (w * i as f64).cos())
                .collect();
            stage.process(&mut [x.as_mut_slice()]);
            let tail = &x[settle..];
            let h1 = dft(tail, w, 1).norm();
            let gain_db = 20.0 * (h1 / amp).log10();
            assert!(
                (gain_db - p.gain_db).abs() < 0.05,
                "{} Hz {} dBFS: gain {gain_db} vs {}",
                p.freq_hz,
                p.input_dbfs,
                p.gain_db
            );
            for (i, &want) in p.harmonics_db.iter().enumerate() {
                let k = i + 2;
                if want <= -150.0 || k as f64 * p.freq_hz > 20_000.0 {
                    continue;
                }
                let got = 20.0 * (dft(tail, w, k).norm() / h1).log10();
                assert!(
                    (got - want).abs() < 0.05,
                    "{} Hz {} dBFS H{k}: simulated {got:.3} vs readout {want:.3}",
                    p.freq_hz,
                    p.input_dbfs
                );
            }
        }
        assert!(readout.peak_gain_db > plain.peak_gain_db);
        assert!(
            (readout.peak_gain_db - plain.peak_gain_db - os.peak_gain_db).abs() < 1e-9,
            "{} {} {}",
            readout.peak_gain_db,
            plain.peak_gain_db,
            os.peak_gain_db
        );
        assert_ne!(readout.level_vs_off_db, plain.level_vs_off_db);
    }
}

#[test]
fn an_output_stage_alone_reaches_its_bound_and_never_passes_it() {
    for rate in [48_000.0, 96_000.0, 768_000.0] {
        let cfg = with_output(HarmonicsAnalysisConfig {
            enabled: true,
            layers: Vec::new(),
            ..Default::default()
        });
        let mut stage = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
        let bound = 10f64.powf(stage.peak_gain_db() / 20.0);
        let l1 = stage.output_l1();
        assert!((bound / l1 - 1.0).abs() < 1e-12, "{bound} {l1}");
        let n = 1 << 20;
        let mut h = vec![0.0; n];
        h[0] = 1.0;
        stage.process(&mut [h.as_mut_slice()]);
        stage.reset();
        let mut x: Vec<f64> = (0..n).map(|i| h[n - 1 - i].signum()).collect();
        stage.process(&mut [x.as_mut_slice()]);
        let peak = x.iter().fold(0.0f64, |m, v| m.max(v.abs()));
        assert!(peak <= bound, "{rate}: {peak} > {bound}");
        assert!(peak >= bound * (1.0 - 1e-4), "{rate}: {peak} vs {bound}");
    }
}

#[test]
fn full_scale_stays_within_the_bound_with_an_output_stage() {
    let rate = 96_000.0;
    {
        let cfg = with_output(layers(&["triode", "output_transformer"]));
        let stage = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
        let bound = 10f64.powf(stage.peak_gain_db() / 20.0);
        // The output stage adds its L1 norm to layers that do not depend on
        // it (a transformer core does: on the bench it runs through the DC
        // blocker, in front of a transformer stage it does not).
        let tube = with_output(layers(&["triode", "tape"]));
        let with = Harmonics::try_analysis(&tube, rate, 1).unwrap();
        let plain = {
            let mut c = tube.clone();
            c.output_stage = None;
            Harmonics::try_analysis(&c, rate, 1).unwrap()
        };
        assert!(
            (with.peak_gain_db() - plain.peak_gain_db() - 20.0 * with.output_l1().log10()).abs()
                < 1e-9
        );
        // Full-scale squares and sines, the impulse response's sign
        // pattern, and noise.
        let n = 1 << 18;
        let mut h = vec![0.0; n];
        h[0] = 1.0;
        {
            let mut alone = Harmonics::try_analysis(
                &with_output(HarmonicsAnalysisConfig {
                    enabled: true,
                    layers: Vec::new(),
                    ..Default::default()
                }),
                rate,
                1,
            )
            .unwrap();
            alone.process(&mut [h.as_mut_slice()]);
        }
        let mut seed = 1u64;
        let mut inputs: Vec<Vec<f64>> = vec![(0..n).map(|i| h[n - 1 - i].signum()).collect()];
        for f in [30.0, 95.0, 1_000.0, 9_000.0, 19_000.0] {
            inputs.push(
                (0..n)
                    .map(|i| (TAU * f * i as f64 / rate).sin().signum())
                    .collect(),
            );
            inputs.push((0..n).map(|i| (TAU * f * i as f64 / rate).sin()).collect());
        }
        inputs.push(
            (0..n)
                .map(|_| {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                    ((seed >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0
                })
                .collect(),
        );
        for mut x in inputs {
            let mut st = stage.clone();
            st.reset();
            st.process(&mut [x.as_mut_slice()]);
            let peak = x.iter().fold(0.0f64, |m, v| m.max(v.abs()));
            assert!(peak <= bound, "{peak} > {bound}");
        }
    }
}

#[test]
fn the_live_tap_aligns_its_input_with_a_delaying_stage() {
    // Tape delays the sound (its oversampler and playback gap): the tap's
    // input is delayed to match, so a quiet tone's output is its input times
    // the gain (up to the playback filters' phase), inline and on channel
    // workers.
    let rate = 44_100;
    let cfg = HarmonicsAnalysisConfig::from_preset("tape_master").unwrap();
    assert!(
        Harmonics::try_analysis(&cfg, f64::from(rate), 2)
            .unwrap()
            .latency_frames()
            > 20
    );
    let pool = audivane_dsp_core::chain::workers::LanePool::spawn(1, |_| {}).unwrap();
    assert!(pool.wait_started(std::time::Duration::from_secs(10)));
    pool.set_min_wait(std::time::Duration::from_secs(60));
    for split in [false, true] {
        let mut chain = Chain::new(ChainSpec {
            config: ChainConfig {
                harmonics: Some(wiring::fitted(cfg.clone())),
                ..ChainConfig::neutral()
            },
            sample_rate: rate,
            channels: 2,
            max_block: 1024,
            irs: None,
        });
        if split {
            assert!(chain.attach_workers(&pool), "the chain splits");
        }
        chain.set_harmonics_tap(true);
        let (mut xy, mut xx, mut yy) = (0.0f64, 0.0f64, 0.0f64);
        let mut fit = Vec::new();
        for b in 0..40 {
            let input: Vec<f32> = (0..2048)
                .map(|i| {
                    let n = b * 1024 + i / 2;
                    (0.01 * (TAU * 1_000.0 * n as f64 / f64::from(rate)).sin()) as f32
                })
                .collect();
            let mut out = vec![0i32; 2048];
            chain.process_f32(&input, &mut out);
            let t = chain.harmonics_tap().unwrap();
            if b >= 10 {
                for (&x, &y) in t.input.iter().zip(t.output) {
                    let (x, y) = (f64::from(x), f64::from(y));
                    xy += x * y;
                    xx += x * x;
                    yy += y * y;
                    fit.push((x, y));
                }
            }
        }
        let g = xy / xx;
        let err: f64 = fit.iter().map(|&(x, y)| (y - g * x).powi(2)).sum();
        let err_db = 10.0 * (err / yy).log10();
        assert!(
            (g - 1.0).abs() < 0.05 && err_db < -30.0,
            "split {split}: gain {g:.3}, the rest {err_db:.1} dB"
        );
    }
}

#[test]
fn tape_readouts_at_high_rates_simulate_at_the_output_rate() {
    // At 384 kHz a 3.75 ips tape's harmonics of treble tones land far above
    // 48 kHz: the readout runs the tape at the output rate, so they match
    // the stage itself.
    let rate = 384_000.0;
    let cfg = HarmonicsAnalysisConfig::from_preset("tape_slow").unwrap();
    let readout = harmonics::readout(&cfg, rate, true).unwrap();
    let mut checked = 0;
    for p in readout
        .freq_sweep
        .iter()
        .filter(|p| p.freq_hz >= 5_000.0 && p.input_dbfs >= -0.5)
    {
        let mut stage = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
        // Whole cycles of the exact tone (a gap null sits near 48 kHz).
        let cycles = (1..1000)
            .find(|&m| (f64::from(m) * rate / p.freq_hz).fract().abs() < 1e-9)
            .unwrap();
        let span = (f64::from(cycles) * rate / p.freq_hz).round() as usize;
        let measure = span * (rate as usize / 20 / span).max(1);
        let settle = rate as usize / 2;
        let amp = 10f64.powf(p.input_dbfs / 20.0);
        let w = TAU * p.freq_hz / rate;
        let mut x: Vec<f64> = (0..settle + measure)
            .map(|i| amp * (w * i as f64).cos())
            .collect();
        stage.process(&mut [x.as_mut_slice()]);
        let tail = &x[settle..];
        let h1 = dft(tail, w, 1).norm();
        let gain_db = 20.0 * (h1 / amp).log10();
        assert!(
            (gain_db - p.gain_db).abs() < 0.1,
            "{} Hz: gain {gain_db:.2} vs {:.2}",
            p.freq_hz,
            p.gain_db
        );
        for (i, &want) in p.harmonics_db.iter().enumerate() {
            let k = i + 2;
            if want <= -70.0 || k as f64 * p.freq_hz > 0.45 * rate {
                continue;
            }
            let got = 20.0 * (dft(tail, w, k).norm() / h1).log10();
            assert!(
                (got - want).abs() < 0.5,
                "{} Hz H{k} ({:.0} Hz): simulated {got:.2} vs readout {want:.2}",
                p.freq_hz,
                k as f64 * p.freq_hz
            );
            if k as f64 * p.freq_hz > 48_000.0 {
                checked += 1;
            }
        }
    }
    assert!(checked > 0, "no harmonic above 48 kHz was compared");
}

#[test]
fn a_reset_clears_the_live_taps_delayed_input() {
    let rate = 44_100;
    let mut chain = Chain::new(ChainSpec {
        config: ChainConfig {
            harmonics: audivane_protocol::HarmonicsConfig::from_preset("tape_master"),
            ..ChainConfig::neutral()
        },
        sample_rate: rate,
        channels: 2,
        max_block: 1024,
        irs: None,
    });
    chain.set_harmonics_tap(true);
    let loud: Vec<f32> = (0..2048)
        .map(|i| (0.5 * (TAU * 1_000.0 * (i / 2) as f64 / f64::from(rate)).sin()) as f32)
        .collect();
    let mut out = vec![0i32; 2048];
    chain.process_f32(&loud, &mut out);
    chain.reset();
    assert!(chain.harmonics_tap().is_none(), "no block since the reset");
    chain.process_f32(&vec![0.0; 2048], &mut out);
    let t = chain.harmonics_tap().unwrap();
    assert!(
        t.input
            .iter()
            .chain(t.input0)
            .chain(t.input1)
            .all(|&v| v == 0.0),
        "the tap's input after a reset is silence"
    );
}

#[test]
fn oversampled_load_tap_keeps_its_audio_clock_through_worker_takeover() {
    use audivane_dsp_core::{chain::workers::LanePool, convolution::matrix::ConvIrs};
    use audivane_protocol::ConvolutionConfig;

    let cfg = wiring::fitted_system("pp_amp");
    let pool = LanePool::spawn(1, |_| {}).unwrap();
    assert!(pool.wait_started(std::time::Duration::from_secs(10)));
    pool.set_min_wait(std::time::Duration::from_secs(60));
    let new_chain = || {
        Chain::try_new(ChainSpec {
            config: ChainConfig {
                harmonics: Some(wiring::fitted(cfg.clone())),
                convolution: vec![ConvolutionConfig {
                    name: None,
                    enabled: true,
                    ir_path: "unused.wav".into(),
                    gain_db: 0.0,
                    matrix: None,
                    calibration: true,
                    ir_lead: None,
                }],
                ..ChainConfig::neutral()
            },
            sample_rate: 48_000,
            channels: 2,
            max_block: 256,
            irs: Some(ConvIrs::Channels(vec![vec![1.0]])),
        })
        .unwrap()
    };

    let mut serial = new_chain();
    let mut workers = new_chain();
    let delay = serial.latency_out_frames();
    let load_delay = 78;
    assert_eq!(delay, serial.conv_latency_frames() + load_delay);
    assert!(workers.attach_workers(&pool));
    let mut next = new_chain();
    assert!(next.attach_workers(&pool));
    serial.set_harmonics_tap(true);
    workers.set_harmonics_tap(true);

    // Two 13-frame blocks before takeover contain both FIR history and
    // knob changes that are still on their way through the stage.
    const BLOCK: usize = 13;
    let change = delay.div_ceil(BLOCK) + 12;
    let signal: Vec<f32> = (0..(change + 35) * BLOCK)
        .map(|n| (0.85 * (0.123 * n as f64).sin()) as f32)
        .collect();
    for (block, left) in signal.as_chunks::<BLOCK>().0.iter().enumerate() {
        let volume = if block < change { -4.0 } else { -18.0 };
        if block == change + 2 {
            assert!(next.take_over_upstream(&mut workers, usize::MAX));
            std::mem::swap(&mut workers, &mut next);
            workers.set_harmonics_tap(true);
        }
        let frames: Vec<f32> = left.iter().flat_map(|&x| [x, 0.0]).collect();
        let mut a = [0; BLOCK * 2];
        let mut b = a;
        serial.set_harmonics_master_volume(volume);
        workers.set_harmonics_master_volume(volume);
        serial.process_f32(&frames, &mut a);
        workers.process_f32(&frames, &mut b);
        assert_eq!(a, b, "block {block}");

        let a = serial.harmonics_tap().unwrap();
        let b = workers.harmonics_tap().unwrap();
        assert_eq!(a.output, b.output);
        assert_eq!(a.layers[0].sag_db, b.layers[0].sag_db);
        for (i, &v) in b.input0.iter().enumerate() {
            let n = block * BLOCK + i;
            let expected = n.checked_sub(delay).map_or(0.0, |n| signal[n]);
            assert!((v - expected).abs() < 2e-7, "input tap at frame {n}");
        }
        assert!(b.input1.iter().all(|&x| x == 0.0));
    }
}

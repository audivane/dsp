//! A/B level matching and shared headroom on the built pair: the analytic
//! K-weighted offset against an offline LUFS measurement, the IR and
//! upsampler terms, the auto headroom, per-side over attribution and
//! block-size independence.

use audivane_dsp_core::Stage;
use audivane_dsp_core::chain::{AbChain, Chain, ChainSpec, Side};
use audivane_dsp_core::eq::biquad::Eq;
use audivane_dsp_core::level::ab_level::{AbLevel, AbOffset};
use audivane_dsp_core::level::gain::StereoGainRamp;
use audivane_dsp_core::level::loudness::{LufsMeter, Weighting};
use audivane_dsp_core::math::db::db_to_lin;
use audivane_protocol::ipc::AbHeadroom;
use audivane_protocol::{
    Band, ChainConfig, ConvolutionConfig, CrossfeedConfig, DitherKind, EqProfile, FilterType,
    LimiterConfig, LimiterMode, OutputConfig, TiltConfig,
};
use realfft::RealFftPlanner;
use rustfft::num_complex::Complex64;
use std::f64::consts::PI;

const FS: u32 = 48_000;
const BLOCK: usize = 1024;

fn output() -> OutputConfig {
    OutputConfig {
        bits: 32,
        dither: DitherKind::None,
    }
}

fn config() -> ChainConfig {
    ChainConfig {
        output: output(),
        ..ChainConfig::neutral()
    }
}

fn spec(config: ChainConfig, irs: Option<Vec<Vec<f64>>>) -> ChainSpec {
    ChainSpec {
        config,
        sample_rate: FS,
        channels: 2,
        max_block: BLOCK,
        irs: irs.map(Into::into),
    }
}

fn band(kind: FilterType, freq_hz: f64, gain_db: f64, q: f64) -> Band {
    Band {
        kind,
        freq_hz,
        gain_db,
        q,
        enabled: true,
    }
}

fn eq(preamp_db: f64, bands: Vec<Band>) -> ChainConfig {
    ChainConfig {
        eq: Some(EqProfile {
            name: "test".into(),
            preamp_db,
            bands,
            ..Default::default()
        }),
        ..config()
    }
}

fn with_conv(mut c: ChainConfig) -> ChainConfig {
    c.convolution = vec![ConvolutionConfig {
        name: None,
        enabled: true,
        ir_path: "test.wav".into(),
        gain_db: 0.0,
        matrix: None,
        calibration: false,
        ir_lead: None,
    }];
    c
}

fn analytic(weighting: Weighting) -> AbLevel {
    AbLevel {
        offset: AbOffset::Analytic(weighting),
        headroom: AbHeadroom::Fixed { db: 0.0 },
    }
}

fn offset(a: ChainSpec, b: ChainSpec) -> f64 {
    AbChain::new(a, b, analytic(Weighting::K))
        .unwrap()
        .gains()
        .offset_db
}

struct Noise(u64);

impl Noise {
    fn next(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        let r = self.0 ^ (self.0 >> 29);
        ((r >> 11) as f64 + 1.0) / (1u64 << 53) as f64
    }

    fn gauss(&mut self) -> f64 {
        let (u, v) = (self.next(), self.next());
        (-2.0 * u.ln()).sqrt() * (2.0 * PI * v).cos()
    }
}

/// Pink noise built in the frequency domain, power 1/f over the analytic
/// reference band (20 Hz to 20 kHz, zero outside), RMS 0.1.
fn pink(seed: u64, frames: usize, fs: f64) -> Vec<f64> {
    let n = frames.next_power_of_two();
    let ifft = RealFftPlanner::<f64>::new().plan_fft_inverse(n);
    let mut spec = ifft.make_input_vec();
    let mut noise = Noise(seed);
    let bins = spec.len();
    for (k, bin) in spec.iter_mut().enumerate() {
        let f = k as f64 * fs / n as f64;
        *bin = if !(20.0..=20_000.0).contains(&f) || k == bins - 1 {
            Complex64::new(0.0, 0.0)
        } else {
            Complex64::new(noise.gauss(), noise.gauss()) / f.sqrt()
        };
    }
    let mut out = ifft.make_output_vec();
    ifft.process(&mut spec, &mut out).unwrap();
    out.truncate(frames);
    let rms = (out.iter().map(|x| x * x).sum::<f64>() / frames as f64).sqrt();
    out.iter().map(|x| 0.1 * x / rms).collect()
}

/// Interleaved stereo pink noise (the analytic reference) with
/// inter-channel correlation `rho`.
fn stereo_pink(rho: f64, seconds: f64) -> Vec<f32> {
    let frames = (seconds * f64::from(FS)) as usize;
    let fs = f64::from(FS);
    let (c, u1, u2) = (
        pink(1, frames, fs),
        pink(2, frames, fs),
        pink(3, frames, fs),
    );
    let (a, b) = (rho.sqrt(), (1.0 - rho).sqrt());
    (0..frames)
        .flat_map(|i| [(a * c[i] + b * u1[i]) as f32, (a * c[i] + b * u2[i]) as f32])
        .collect()
}

/// Integrated loudness of `chain`'s output for `input`, skipping 1 s.
fn chain_lufs(spec: ChainSpec, input: &[f32]) -> f64 {
    let mut chain = Chain::new(spec);
    let rate = f64::from(chain.output_rate());
    let mut l = Vec::new();
    let mut r = Vec::new();
    let mut out = vec![0i32; chain.max_output_frames() * 2];
    for block in input.chunks(BLOCK * 2) {
        let n = chain.output_frames(block.len() / 2);
        chain.process_f32(block, &mut out);
        for f in out[..n * 2].as_chunks::<2>().0 {
            l.push(f64::from(f[0]) / 2_147_483_648.0);
            r.push(f64::from(f[1]) / 2_147_483_648.0);
        }
    }
    let skip = rate as usize;
    let mut meter = LufsMeter::new(rate, 2);
    meter.push(&[&l[skip..], &r[skip..]]);
    meter.integrated_lufs()
}

/// Test 3: the analytic K-weighted offset against an offline LUFS
/// measurement of 60 s of pink noise (correlation 0.5) through both chains.
#[test]
fn analytic_k_offset_matches_offline_lufs() {
    let input = stereo_pink(0.5, 60.0);
    let a = config();
    let reference = chain_lufs(spec(a.clone(), None), &input);
    let headphone = eq(
        -6.5,
        vec![
            band(FilterType::LowShelf, 105.0, 6.5, 0.71),
            band(FilterType::Peaking, 60.0, -1.5, 0.6),
            band(FilterType::Peaking, 180.0, -2.8, 0.9),
            band(FilterType::Peaking, 650.0, 1.6, 1.4),
            band(FilterType::Peaking, 1_400.0, -1.9, 2.0),
            band(FilterType::Peaking, 2_800.0, 3.4, 2.2),
            band(FilterType::Peaking, 4_200.0, -2.6, 3.0),
            band(FilterType::Peaking, 6_300.0, 4.1, 3.5),
            band(FilterType::Peaking, 8_900.0, -3.2, 4.0),
            band(FilterType::HighShelf, 10_000.0, 2.0, 0.71),
        ],
    );
    let mut tilt = config();
    tilt.eq = Some(EqProfile {
        name: "tilt".into(),
        tilt: Some(TiltConfig {
            enabled: true,
            slope_db_per_oct: None,
            total_db: Some(-3.0),
            ..TiltConfig::default()
        }),
        ..Default::default()
    });
    let crossfeed = ChainConfig {
        crossfeed: Some(CrossfeedConfig {
            width: 1.5,
            ..CrossfeedConfig::default()
        }),
        ..config()
    };
    let rows = [
        (
            "bass shelf +6 dB @105 Hz",
            eq(0.0, vec![band(FilterType::LowShelf, 105.0, 6.0, 0.71)]),
        ),
        (
            "treble shelf -4 dB @8 kHz",
            eq(0.0, vec![band(FilterType::HighShelf, 8_000.0, -4.0, 0.71)]),
        ),
        (
            "presence +4 dB @3 kHz",
            eq(0.0, vec![band(FilterType::Peaking, 3_000.0, 4.0, 1.0)]),
        ),
        ("tilt -3 dB total", tilt),
        ("10-band headphone EQ", headphone),
        ("crossfeed bs2b, width 1.5", crossfeed),
    ];
    let mut worst: f64 = 0.0;
    for (name, b) in rows {
        let analytic = offset(spec(a.clone(), None), spec(b.clone(), None));
        let measured = reference - chain_lufs(spec(b, None), &input);
        let err = analytic - measured;
        eprintln!("{name}: analytic {analytic:+.3} dB, LUFS {measured:+.3} dB, error {err:+.3} dB");
        worst = worst.max(err.abs());
        assert!(err.abs() < 0.1, "{name}: {analytic:+.3} vs {measured:+.3}");
    }
    eprintln!("worst error {worst:.3} dB");
}

/// Test 4: the IR magnitude enters the analytic offset exactly.
#[test]
fn ir_magnitude_enters_the_offset() {
    // One tap of 0.5: B is exactly 6.02 dB quieter.
    let half = offset(
        spec(config(), None),
        spec(with_conv(config()), Some(vec![vec![0.5]])),
    );
    let want = 20.0 * 2.0_f64.log10();
    assert!((half - want).abs() < 1e-9, "{half} vs {want}");

    // A shelf as an IR matches the same shelf as a biquad, offset and peak.
    let shelf = eq(0.0, vec![band(FilterType::LowShelf, 105.0, 6.0, 0.71)]);
    let mut biquad = Eq::new(shelf.eq.as_ref().unwrap(), f64::from(FS), 1).unwrap();
    let mut ir = vec![0.0; 1 << 16];
    ir[0] = 1.0;
    biquad.process(&mut [ir.as_mut_slice()]);
    let level = AbLevel {
        offset: AbOffset::Analytic(Weighting::K),
        headroom: AbHeadroom::Auto,
    };
    let as_eq = AbChain::new(spec(config(), None), spec(shelf, None), level)
        .unwrap()
        .gains();
    let as_ir = AbChain::new(
        spec(config(), None),
        spec(with_conv(config()), Some(vec![ir])),
        level,
    )
    .unwrap()
    .gains();
    assert!(
        (as_eq.offset_db - as_ir.offset_db).abs() < 0.01,
        "{as_eq:?} vs {as_ir:?}"
    );
    assert!(
        (as_eq.bound_db.unwrap() - as_ir.bound_db.unwrap()).abs() < 0.01,
        "{as_eq:?} vs {as_ir:?}"
    );
    assert!(as_eq.bound_db.unwrap() > 5.0, "{as_eq:?}");
    // `auto` starts from 0: the bound is a readout, not the cut.
    assert_eq!((as_eq.headroom_db, as_ir.headroom_db), (0.0, 0.0));
}

/// Test 2: `auto` learns the shared headroom from the music. A +6 dB
/// shelf on B and a 20 Hz sine at full scale (on the shelf's plateau,
/// faded in): the limiter covers the first peaks while the cut steps in,
/// then the cut holds B at A's own level, the limiter holds no headroom for
/// B on top of it and nothing clips. At -20 dB of digital volume the cut
/// is given back at once, and a reset forgets it.
#[test]
fn auto_headroom_learns_from_the_music_after_the_volume() {
    let level = AbLevel {
        offset: AbOffset::Analytic(Weighting::K),
        headroom: AbHeadroom::Auto,
    };
    let a = limited(config(), LimiterMode::AutoHeadroom);
    let b = limited(
        eq(0.0, vec![band(FilterType::LowShelf, 105.0, 6.0, 0.71)]),
        LimiterMode::AutoHeadroom,
    );
    let mut ab = AbChain::new(spec(a, None), spec(b, None), level).unwrap();
    let g = ab.gains();
    assert_eq!(g.headroom_db, 0.0, "a fresh pair starts at 0: {g:?}");
    assert!(g.bound_db.is_some_and(|b| b > 5.0 && b < 6.0), "{g:?}");
    ab.select(Side::B, 0);
    let fs = f64::from(FS);
    let sine = |amp: f64, fade: bool, seconds: f64| -> Vec<f32> {
        let frames = (seconds * fs) as usize;
        (0..frames)
            .flat_map(|i| {
                let t = i as f64 / fs;
                let env = if fade && t < 0.5 {
                    0.5 - 0.5 * (PI * t / 0.5).cos()
                } else {
                    1.0
                };
                let x = (amp * env * (2.0 * PI * 20.0 * t).sin()) as f32;
                [x, x]
            })
            .collect()
    };
    let mut out = vec![0i32; BLOCK * 2];
    let mut gain = StereoGainRamp::unity(FS);
    let mut run = |ab: &mut AbChain, gain: &mut StereoGainRamp, input: &[f32]| {
        let (mut peak, mut events, mut clipped) = (0.0_f64, 0, 0);
        for block in input.chunks(BLOCK * 2) {
            let stats = ab.process_f32_with_gain(block, &mut out, gain);
            clipped += stats.clipped;
            events += stats.limiter.events;
            peak = peak.max(stats.peak);
        }
        (peak, events, clipped)
    };
    // Fade in, then 2 s steady.
    let (_, _, clipped) = run(&mut ab, &mut gain, &sine(1.0, true, 1.0));
    assert_eq!(clipped, 0);
    let learnt = ab.headroom_db();
    // B's shelf peak (about +5.9 dB over A, less B's level match), over A's
    // own need, in 0.5 dB steps.
    assert!(learnt > 3.0 && learnt <= 6.5, "{learnt} {:?}", ab.gains());
    let (peak, events, clipped) = run(&mut ab, &mut gain, &sine(1.0, false, 2.0));
    assert_eq!((events, clipped), (0, 0), "steady: no new steps");
    assert!(
        (ab.headroom_db() - learnt).abs() < 1e-9,
        "never decreasing in a stream"
    );
    let ceiling = db_to_lin(-0.5);
    assert!(peak <= ceiling * 1.000_001, "peak {peak}");

    // -20 dB of digital volume: B's peaks are 14 dB under the ceiling.
    gain.set_targets([0.1; 3], false);
    run(&mut ab, &mut gain, &sine(1.0, false, 0.1));
    assert_eq!(ab.headroom_db(), 0.0, "the volume gives the cut back");
    // Back at full volume, the learnt needs still hold.
    gain.set_targets([1.0; 3], false);
    run(&mut ab, &mut gain, &sine(1.0, false, 0.1));
    assert!((ab.headroom_db() - learnt).abs() < 1e-9);
    // A new stream forgets them.
    ab.reset();
    assert_eq!(ab.headroom_db(), 0.0);
    // Quiet music never needs a cut.
    let (_, _, clipped) = run(&mut ab, &mut gain, &sine(0.25, false, 0.5));
    assert_eq!((ab.headroom_db(), clipped), (0.0, 0));
}

fn limited(mut c: ChainConfig, mode: LimiterMode) -> ChainConfig {
    c.limiter = LimiterConfig {
        mode,
        ..LimiterConfig::default()
    };
    c
}

/// Mono-in-stereo pulses of `amp` at `period` frames, from frame 100.
fn pulse_train(frames: usize, period: usize, amp: f32) -> Vec<f32> {
    (0..frames)
        .flat_map(|i| {
            let x = if i % period == 100 { amp } else { 0.0 };
            [x, x]
        })
        .collect()
}

/// Test 8: the pair's output (gains, ramps, fades, overs) does not depend
/// on the block size.
#[test]
fn ab_output_is_block_size_independent() {
    let mut a = limited(
        eq(-2.0, vec![band(FilterType::LowShelf, 105.0, 6.0, 0.71)]),
        LimiterMode::Limit,
    );
    let mut b = limited(
        eq(0.0, vec![band(FilterType::Peaking, 3_000.0, 4.0, 1.0)]),
        LimiterMode::Limit,
    );
    b.crossfeed = Some(CrossfeedConfig::default());
    // A fast release re-arms the onsets between the pulses.
    a.limiter.release_ms = 10.0;
    b.limiter.release_ms = 10.0;
    let level = AbLevel {
        offset: AbOffset::Analytic(Weighting::K),
        headroom: AbHeadroom::Fixed { db: 0.0 },
    };
    let frames = 20_000;
    // Pink noise with a loud pulse every 4000 frames.
    let pulses = pulse_train(frames, 4_000, 1.5);
    let input: Vec<f32> = stereo_pink(0.5, 1.0)[..frames * 2]
        .iter()
        .zip(&pulses)
        .map(|(x, p)| x + p)
        .collect();
    // The output and the over counts seen before each event and at the end.
    let run = |pattern: &[usize]| -> (Vec<i32>, Vec<[f64; 2]>) {
        let mut ab = AbChain::new(spec(a.clone(), None), spec(b.clone(), None), level).unwrap();
        let events = [5_000, 9_000, 12_000];
        let mut out = vec![0i32; BLOCK * 2];
        let mut all = Vec::with_capacity(frames * 2);
        let (mut pos, mut i) = (0, 0);
        let mut overs = Vec::new();
        while pos < frames {
            if events.contains(&pos) {
                overs.push(ab.overs());
            }
            if pos == events[0] {
                ab.select(Side::B, 960);
            } else if pos == events[1] {
                ab.set_level_offset_db(-2.0);
            } else if pos == events[2] {
                ab.select(Side::A, 0);
            }
            let next = events.iter().copied().find(|&e| e > pos).unwrap_or(frames);
            let n = pattern[i % pattern.len()].min(next - pos);
            i += 1;
            ab.process_f32(&input[pos * 2..(pos + n) * 2], &mut out);
            all.extend_from_slice(&out[..n * 2]);
            pos += n;
        }
        overs.push(ab.overs());
        (all, overs)
    };
    let reference = run(&[1024]);
    let total: f64 = reference.1.iter().map(|o| o[0] + o[1]).sum();
    assert!(total >= 2.0, "the run makes overs: {:?}", reference.1);
    for pattern in [&[1][..], &[7], &[1, 300, 17, 1024, 5, 999]] {
        let got = run(pattern);
        assert!(got.0 == reference.0, "{pattern:?}: output differs");
        assert_eq!(got.1, reference.1, "{pattern:?}");
    }
}

/// The Class AB circuit only builds at 176.4/192 kHz and up, so a pair at
/// 48 kHz x4 matches it only at the upsampled rate: the pair, the gain
/// estimate and the readout. Side A is the same chain with Harmonics off,
/// so each entry point renders the circuit once (B, at +6 dB gain).
#[test]
fn match_output_class_ab_uses_the_upsampled_rate_for_analytic_matching() {
    use audivane_protocol::{
        AmpGain, CircuitSolverRate, HarmonicsDeviceKind, HarmonicsModelKind, RateTarget,
        harmonics_system,
    };

    let mut harmonics = harmonics_system("class_ab_ss_amp").unwrap().to_config();
    let power = harmonics
        .devices
        .iter_mut()
        .find(|device| device.id == "power")
        .unwrap();
    let HarmonicsDeviceKind::Amplifier(amp) = &mut power.kind else {
        panic!("stock power device must be an amplifier");
    };
    amp.active_model = HarmonicsModelKind::Circuit;
    amp.circuit.as_mut().unwrap().solver_rate = CircuitSolverRate::Output;
    harmonics.amp_gain = AmpGain::Plus6;

    let mut a = config();
    a.upsampler.target = RateTarget::Ratio(4);
    let mut b = a.clone();
    b.harmonics = Some(harmonics);
    let level = AbLevel {
        offset: AbOffset::Analytic(Weighting::K),
        headroom: AbHeadroom::Auto,
    };

    let readout = audivane_dsp_core::harmonics::wiring_readout(
        b.harmonics.as_ref().unwrap(),
        192_000.0,
        None,
    )
    .unwrap();
    assert_eq!(readout.rate_hz, 192_000.0);
    assert!((readout.level_vs_off_db - 6.0).abs() < 0.1, "{readout:?}");

    let pair = AbChain::new(spec(a.clone(), None), spec(b.clone(), None), level).unwrap();
    assert_eq!(pair.output_rate(), 192_000);
    assert!(
        (pair.gains().offset_db + 6.0).abs() < 0.1,
        "{:?}",
        pair.gains()
    );
    let estimate = AbChain::estimate_gains(&a, &b, FS, level).unwrap();
    assert!((estimate.offset_db + 6.0).abs() < 0.1, "{estimate:?}");
}

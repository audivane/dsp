//! The one level rule: every cut is covered by the volume where it can
//! be, matching uses the level heard, and the output limiter always runs.
//!
//! - A/B: every stock Harmonics system against Harmonics off plays at the
//!   matched level on clean material (knob at 0 and -8.5 dB), and on hot
//!   material both sides take the same virtual DAC headroom.
//! - The Source point's cut: the knob covers it with the volume digital;
//!   with the volume after the Source point it is the learned need at any
//!   volume.
//! - A recording device (tape) plays before the volume; with the volume
//!   after the path, the amp's drive does not follow it.

use audivane_dsp_core::chain::{AbChain, Chain, ChainSpec, Side};
use audivane_dsp_core::level::ab_level::{AbLevel, AbOffset};
use audivane_dsp_core::level::gain::StereoGainRamp;
use audivane_dsp_core::level::loudness::{LufsMeter, Weighting};
use audivane_protocol::ipc::AbHeadroom;
use audivane_protocol::{
    Band, ChainConfig, DitherKind, EqProfile, FilterType, HarmonicsConfig, HarmonicsVolumePosition,
    LimiterMode, harmonics_system,
};

const FS: u32 = 48_000;
const BLOCK: usize = 1024;
#[cfg(feature = "qualification")]
const SECONDS: f64 = 4.0;
/// Start skipped before measuring.
const SKIP: f64 = 1.0;

fn base(limiter: LimiterMode) -> ChainConfig {
    let mut c = ChainConfig::neutral();
    c.output.dither = DitherKind::None;
    c.output.bits = 32;
    c.limiter.mode = limiter;
    c
}

fn system(id: &str) -> HarmonicsConfig {
    let mut h = harmonics_system(id).unwrap().to_config();
    h.enabled = true;
    h
}

fn spec(config: ChainConfig) -> ChainSpec {
    ChainSpec {
        config,
        sample_rate: FS,
        channels: 2,
        max_block: BLOCK,
        irs: None,
    }
}

/// Stereo pink noise (Kellett's economy filter on xorshift white), RMS at
/// `rms_dbfs`, interleaved.
fn pink(seconds: f64, rms_dbfs: f64) -> Vec<f32> {
    let n = (seconds * f64::from(FS)) as usize;
    let mut seed: u64 = 0x2545_F491_4F6C_DD1D;
    let mut state = [[0.0f64; 3]; 2];
    let mut x = Vec::with_capacity(n * 2);
    for _ in 0..n {
        for s in &mut state {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let w = (seed >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0;
            s[0] = 0.99765 * s[0] + w * 0.099_046_0;
            s[1] = 0.96300 * s[1] + w * 0.296_516_4;
            s[2] = 0.57000 * s[2] + w * 1.052_691_3;
            x.push(s[0] + s[1] + s[2] + w * 0.1848);
        }
    }
    let rms = (x.iter().map(|v| v * v).sum::<f64>() / x.len() as f64).sqrt();
    let g = 10f64.powf(rms_dbfs / 20.0) / rms;
    x.into_iter().map(|v| (v * g) as f32).collect()
}

/// A chain or a pair, played block by block with the knob and the caller's
/// gain at `knob_db`.
trait Play {
    fn block(&mut self, input: &[f32], out: &mut [i32], gain: &mut StereoGainRamp, tap: &mut [f32]);
    fn knob(&mut self, db: f64);
    fn out_frames(&self, frames: usize) -> usize;
}

impl Play for Chain {
    fn block(
        &mut self,
        input: &[f32],
        out: &mut [i32],
        gain: &mut StereoGainRamp,
        tap: &mut [f32],
    ) {
        self.process_f32_with_gain_tapped(input, out, gain, Some(tap));
    }
    fn knob(&mut self, db: f64) {
        self.set_harmonics_master_volume(db);
    }
    fn out_frames(&self, frames: usize) -> usize {
        self.output_frames(frames)
    }
}

impl Play for AbChain {
    fn block(
        &mut self,
        input: &[f32],
        out: &mut [i32],
        gain: &mut StereoGainRamp,
        tap: &mut [f32],
    ) {
        self.process_f32_with_gain_tapped(input, out, gain, Some(tap));
    }
    fn knob(&mut self, db: f64) {
        self.set_harmonics_master_volume(db);
    }
    fn out_frames(&self, frames: usize) -> usize {
        self.output_frames(frames)
    }
}

/// The K-weighted loudness of the float output (LUFS) after [`SKIP`], with
/// the knob at `knob_db`.
fn lufs(p: &mut impl Play, input: &[f32], knob_db: f64) -> f64 {
    let mut gain = StereoGainRamp::unity(FS);
    p.knob(knob_db);
    gain.set_volume_targets(knob_db, 0.0, false, false, false, false);
    let mut meter = LufsMeter::new(f64::from(FS), 2);
    let skip = (SKIP * f64::from(FS)) as usize;
    let mut done = 0;
    let mut out = vec![0i32; BLOCK * 2 * 8];
    let mut tap = vec![0f32; BLOCK * 2 * 8];
    let (mut l, mut r) = (Vec::new(), Vec::new());
    for b in input.chunks(BLOCK * 2) {
        let n = p.out_frames(b.len() / 2);
        p.block(b, &mut out, &mut gain, &mut tap);
        if done >= skip {
            l.clear();
            r.clear();
            for f in tap[..n * 2].chunks(2) {
                l.push(f64::from(f[0]));
                r.push(f64::from(f[1]));
            }
            meter.push(&[&l, &r]);
        }
        done += b.len() / 2;
    }
    meter.integrated_lufs()
}

fn threads() -> usize {
    std::env::var("AUDIVANE_CPUS")
        .ok()
        .and_then(|v| v.parse().ok())
        .or_else(|| std::thread::available_parallelism().ok().map(|n| n.get()))
        .unwrap_or(1)
        .max(1)
}

/// `f` over `items` on a few threads, results in order.
fn par<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: Vec<std::sync::Mutex<Option<R>>> =
        items.iter().map(|_| std::sync::Mutex::new(None)).collect();
    std::thread::scope(|s| {
        for _ in 0..threads().min(items.len()) {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(item) = items.get(i) else { break };
                    *results[i].lock().unwrap() = Some(f(item));
                }
            });
        }
    });
    results
        .into_iter()
        .map(|r| r.into_inner().unwrap().unwrap())
        .collect()
}

fn pair_level() -> AbLevel {
    AbLevel {
        offset: AbOffset::Analytic(Weighting::K),
        headroom: AbHeadroom::Auto,
    }
}

/// Both A/B sides of the pair `a` (Harmonics) against `b` (off), heard at
/// `knob_db`, LUFS. One pair (one analytic match) plays the input on A and
/// then again on B; the meter skips each run's start.
fn pair_lufs(a: &ChainConfig, b: &ChainConfig, input: &[f32], knob_db: f64) -> [f64; 2] {
    let mut ab = AbChain::new(spec(a.clone()), spec(b.clone()), pair_level()).unwrap();
    [Side::A, Side::B].map(|side| {
        ab.select(side, 0);
        lufs(&mut ab, input, knob_db)
    })
}

/// Every stock Harmonics system against Harmonics off: A/B plays both sides
/// at the matched level on clean material (no cut of its own on the amp
/// side, nothing the match leaves out), with the knob at its top and 8.5 dB
/// down.
#[test]
fn representative_systems_match_harmonics_off_on_clean_material() {
    let cases = ["set_amp", "tube_output_stage", "tape_mastering"]
        .into_iter()
        .flat_map(|id| [0.0, -8.5].map(move |knob| (id.to_owned(), knob)))
        .collect::<Vec<_>>();
    assert_clean_matching(&cases, &pink(1.6, -26.0));
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_every_stock_system_matches_harmonics_off_on_clean_material() {
    let input = pink(SECONDS, -26.0);
    let systems = audivane_protocol::harmonics_systems();
    let cases: Vec<(String, f64)> = systems
        .iter()
        .flat_map(|s| [0.0, -8.5].map(|k| (s.id.clone(), k)))
        .collect();
    assert_clean_matching(&cases, &input);
}

fn assert_clean_matching(cases: &[(String, f64)], input: &[f32]) {
    let gaps = par(cases, |(id, knob)| {
        let off = base(LimiterMode::AutoHeadroom);
        let mut on = off.clone();
        on.harmonics = Some(system(id));
        let [a, b] = pair_lufs(&on, &off, input, *knob);
        a - b
    });
    let mut worst: f64 = 0.0;
    for ((id, knob), gap) in cases.iter().zip(&gaps) {
        println!("{id:28} knob {knob:+5.1}: A - B {gap:+.3} dB");
        worst = worst.max(gap.abs());
    }
    for ((id, knob), gap) in cases.iter().zip(&gaps) {
        assert!(
            gap.abs() < 0.2,
            "{id} at knob {knob}: A plays {gap:+.3} dB against B (worst {worst:.3})"
        );
    }
}

/// A +4 dB EQ boost makes loud material ask for virtual DAC headroom.
fn hot(mut c: ChainConfig) -> ChainConfig {
    c.eq = Some(EqProfile {
        preamp_db: 4.0,
        bands: vec![Band {
            kind: FilterType::Peaking,
            freq_hz: 1_000.0,
            gain_db: 0.0,
            q: 1.0,
            enabled: true,
        }],
        ..EqProfile::default()
    });
    c
}

/// A hot and a clean copy of the same material (`loud` 20 dB over `quiet`).
#[cfg(feature = "qualification")]
fn material() -> (Vec<f32>, Vec<f32>) {
    let loud = pink(SECONDS, -12.0);
    let quiet: Vec<f32> = loud.iter().map(|x| x * 0.1).collect();
    (loud, quiet)
}

/// Measure an actual learned cut against a fresh copy at the same knob.
/// A coherent quiet tone makes the cut and its reported level observable
/// without changing how hard the nonlinearity is excited.
#[test]
fn the_source_cut_follows_the_volume_position() {
    let tone = |amplitude: f32| {
        (0..BLOCK)
            .flat_map(|i| {
                let x = amplitude * (std::f32::consts::TAU * (i % 128) as f32 / 128.0).sin();
                [x, x]
            })
            .collect::<Vec<_>>()
    };
    let (train, probe) = (tone(0.97), tone(0.025));
    for position in [
        HarmonicsVolumePosition::Digital,
        HarmonicsVolumePosition::pot(),
        HarmonicsVolumePosition::Device {
            device: "power".into(),
        },
        HarmonicsVolumePosition::AfterHarmonics,
    ] {
        let mut c = hot(base(LimiterMode::AutoHeadroom));
        let mut h = system("set_amp");
        h.volume_position = position.clone();
        c.harmonics = Some(h);
        let mut learned = Chain::new(spec(c.clone()));
        let mut fresh = Chain::new(spec(c));
        assert!(learned.limiter().is_some());
        let mut gain = StereoGainRamp::unity(FS);
        let mut out = [0; 2 * BLOCK];
        for _ in 0..16 {
            learned.process_f32_with_gain(&train, &mut out, &mut gain);
        }
        let mut tap = [0.0; 2 * BLOCK];
        let measure = |chain: &mut Chain, knob| {
            chain.set_harmonics_master_volume(knob);
            let mut gain = StereoGainRamp::unity(FS);
            gain.set_volume_targets(knob, 0.0, false, false, false, false);
            let last = (0..48)
                .map(|_| {
                    chain.process_f32_with_gain_tapped(&probe, &mut out, &mut gain, Some(&mut tap))
                })
                .last()
                .unwrap();
            let power = tap.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>();
            assert!(
                power > 1e-8 && last.clipped == 0,
                "{position:?}: quiet probe"
            );
            (10.0 * power.log10(), last.limiter)
        };
        let mut measure = measure;
        for knob in [0.0, -20.0] {
            let (trained, status) = measure(&mut learned, knob);
            let (clean, reference) = measure(&mut fresh, knob);
            assert!(status.learned_db >= 1.0 && status.learned_db < 20.0);
            assert_eq!(reference.learned_db, 0.0);
            let expected = if position == HarmonicsVolumePosition::Digital {
                (status.learned_db + knob).max(0.0)
            } else {
                status.learned_db
            };
            assert!(
                (status.headroom_db - expected).abs() < 0.01,
                "{position:?} at {knob}: status {status:?}, expected {expected}"
            );
            assert!(
                (clean - trained - expected).abs() < 0.1,
                "{position:?} at {knob}: heard {:.2} dB of {expected}",
                clean - trained
            );
        }
    }
}

/// The Source point's cut against the volume position: with the volume
/// digital (the knob before the virtual DAC) the knob covers it, so 20 dB
/// down the hot material plays 20 dB over the clean one (as without any
/// headroom); with the volume after the Source point (a pot, a device's
/// pot, after the path) the applied cut equals the learned need at any
/// volume, and the status reports it whole. At the knob's top the output
/// limiter (which always runs, amp or not) keeps the DAC under its ceiling.
#[cfg(feature = "qualification")]
#[test]
fn qualification_source_cut_follows_the_volume_position() {
    let (loud, quiet) = material();
    let positions = [
        HarmonicsVolumePosition::Digital,
        HarmonicsVolumePosition::pot(),
        HarmonicsVolumePosition::Device {
            device: "power".into(),
        },
        HarmonicsVolumePosition::AfterHarmonics,
    ];
    let results = par(&positions, |position| {
        let mut c = hot(base(LimiterMode::AutoHeadroom));
        let mut h = system("set_amp");
        h.volume_position = position.clone();
        c.harmonics = Some(h);
        let chain = |c: &ChainConfig| Chain::new(spec(c.clone()));
        let mut probe = chain(&c);
        assert!(probe.limiter().is_some(), "{position:?}: the limiter runs");
        let mut low_chain = chain(&c);
        let low = lufs(&mut low_chain, &loud, -20.0) - lufs(&mut chain(&c), &quiet, -20.0);
        let top = lufs(&mut probe, &loud, 0.0) - lufs(&mut chain(&c), &quiet, 0.0);
        // The status at -20 dB on the knob, after the loud material.
        let mut out = vec![0i32; BLOCK * 2 * 8];
        let stats = low_chain.process_f32(&loud[..BLOCK * 2], &mut out);
        (
            low,
            top,
            stats.limiter.learned_db,
            stats.limiter.headroom_db,
        )
    });
    for (position, (low, top, learned, heard)) in positions.iter().zip(&results) {
        println!(
            "{position:?}: hot over clean {low:.2} dB at -20, {top:.2} dB at 0; learned {learned:.1}, heard at -20 {heard:.1}"
        );
        assert!(
            *learned >= 1.0,
            "{position:?}: the Source learned {learned}"
        );
        if *position == HarmonicsVolumePosition::Digital {
            assert!(
                (low - 20.0).abs() < 0.1,
                "{position:?}: at -20 the hot material plays {low:.2} dB over the clean one"
            );
            assert!(
                *heard < 0.01,
                "{position:?}: at -20 the status reports {heard}"
            );
        } else {
            for (at, level) in [("-20", low), ("the top", top)] {
                assert!(
                    (level - (20.0 - learned)).abs() < 0.1,
                    "{position:?}: at {at} the hot material plays {level:.2} dB over the \
                     clean one with {learned} dB learned"
                );
            }
            assert!(
                (heard - learned).abs() < 0.01,
                "{position:?}: at -20 the status reports {heard} of {learned}"
            );
        }
        assert!(
            *top < 20.0 - 0.5,
            "{position:?}: at the top the headroom is heard ({top:.2})"
        );
    }
}

/// A/B on hot material, a Harmonics side against Harmonics off: one virtual
/// DAC headroom for both sides, so they stay matched at the knob's top
/// (where it is heard) and 12 dB down (where it is given back).
#[test]
fn both_sides_share_the_virtual_dac_headroom() {
    assert_shared_headroom_matching(&pink(1.6, -12.0));
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_both_sides_share_the_virtual_dac_headroom() {
    let (loud, _) = material();
    assert_shared_headroom_matching(&loud);
}

fn assert_shared_headroom_matching(loud: &[f32]) {
    let off = hot(base(LimiterMode::AutoHeadroom));
    let mut on = off.clone();
    on.harmonics = Some(system("set_amp"));
    let knobs = [0.0, -12.0];
    let gaps = par(&knobs, |knob| {
        let [a, b] = pair_lufs(&on, &off, loud, *knob);
        a - b
    });
    for (knob, gap) in knobs.iter().zip(&gaps) {
        println!("knob {knob:+5.1}: A - B {gap:+.3} dB");
        assert!(
            gap.abs() < 0.2,
            "knob {knob}: A plays {gap:+.3} dB against B"
        );
    }
}

/// A tape right after the Source is part of the record: it plays before the
/// volume, so turning the volume down scales its output exactly (no
/// nonlinear device after the knob in `tape_mastering`).
#[test]
fn a_recording_device_never_follows_the_volume() {
    let mut c = base(LimiterMode::Off);
    c.harmonics = Some(system("tape_mastering"));
    // Under the virtual DAC's full scale at the knob's top.
    let input = pink(2.0, -20.0);
    let render = |knob: f64| {
        let mut chain = Chain::new(spec(c.clone()));
        chain.set_harmonics_master_volume(knob);
        let mut gain = StereoGainRamp::unity(FS);
        gain.set_volume_targets(knob, 0.0, false, false, false, false);
        let mut out = vec![0i32; BLOCK * 2];
        let mut tap = vec![0f32; BLOCK * 2];
        let mut all = Vec::new();
        for b in input.chunks(BLOCK * 2) {
            chain.process_f32_with_gain_tapped(b, &mut out, &mut gain, Some(&mut tap));
            all.extend_from_slice(&tap[..b.len()]);
        }
        all
    };
    let (top, down) = (render(0.0), render(-20.0));
    let peak = top.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    assert!(peak > 0.05, "the tape plays ({peak})");
    // Once the Source has learned its headroom (it steps up on the first
    // peaks, ramped where the knob sits).
    let settled = FS as usize;
    let worst = top[settled..]
        .iter()
        .zip(&down[settled..])
        .map(|(a, b)| (a * 0.1 - b).abs())
        .fold(0.0f32, f32::max);
    assert!(
        worst < 1e-5 * peak,
        "the tape follows the volume: {worst} off a peak of {peak}"
    );
}

/// With the volume after the Harmonics path the amp runs at a fixed drive:
/// the volume is the chain's digital end volume, so the output at -20 dB
/// is the output at 0 dB, 20 dB down.
#[test]
fn after_the_path_the_amp_keeps_its_drive() {
    let mut c = base(LimiterMode::Off);
    let mut h = system("set_amp");
    h.volume_position = HarmonicsVolumePosition::AfterHarmonics;
    c.harmonics = Some(h);
    let input = pink(1.0, -10.0);
    let render = |knob: f64| {
        let mut chain = Chain::new(spec(c.clone()));
        assert!(!chain.volume_in_harmonics());
        chain.set_harmonics_master_volume(knob);
        let mut gain = StereoGainRamp::unity(FS);
        gain.set_volume_targets(knob, 0.0, false, false, false, false);
        let mut out = vec![0i32; BLOCK * 2];
        let mut tap = vec![0f32; BLOCK * 2];
        let mut all = Vec::new();
        for b in input.chunks(BLOCK * 2) {
            chain.process_f32_with_gain_tapped(b, &mut out, &mut gain, Some(&mut tap));
            all.extend_from_slice(&tap[..b.len()]);
        }
        all
    };
    let (top, down) = (render(0.0), render(-20.0));
    let peak = top.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    let worst = top
        .iter()
        .zip(&down)
        .map(|(a, b)| (a * 0.1 - b).abs())
        .fold(0.0f32, f32::max);
    assert!(
        worst < 1e-5 * peak,
        "the drive follows the volume: {worst} off a peak of {peak}"
    );
}

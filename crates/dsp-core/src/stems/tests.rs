use super::*;
use audivane_protocol::ipc::{StemControl, StemCrossfeed, StemDynamics, StemStereo};
use audivane_protocol::{Band, FilterType, StereoWidthShape};

const RATE: f64 = 48_000.0;

fn noise(n: usize, seed: &mut u64) -> Vec<f32> {
    (0..n)
        .map(|_| {
            *seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (((*seed >> 11) as f64) / ((1u64 << 53) as f64) * 2.0 - 1.0) as f32 * 0.25
        })
        .collect()
}

fn ctl(gain_db: f64, muted: bool, eq: Vec<Band>) -> StemControl {
    StemControl {
        gain_db,
        muted,
        eq,
        ..StemControl::default()
    }
}

fn peaking(freq_hz: f64, gain_db: f64) -> Band {
    Band {
        kind: FilterType::Peaking,
        freq_hz,
        gain_db,
        q: 1.0,
        enabled: true,
    }
}

fn target(controls: &[StemControl]) -> MixTarget {
    let refs: Vec<Option<&StemControl>> = controls.iter().map(Some).collect();
    MixTarget::design(&refs, RATE)
}

#[test]
fn neutral_mix_is_the_delayed_input_bit_for_bit() {
    let mut seed = 1;
    let k = 4;
    let frames = 4096;
    let dry = noise(frames * 2, &mut seed);
    let stems = noise(frames * k * 2, &mut seed);
    let mut m = StemMixer::new(k, RATE);
    m.fade_wet(true, 0);
    let mut out = dry.clone();
    m.process(&mut out, &stems, frames);
    assert_eq!(out, dry);
    assert!(m.is_neutral());
}

#[test]
fn mute_subtracts_the_stem() {
    let mut seed = 3;
    let k = 4;
    let frames = 2048;
    let dry = noise(frames * 2, &mut seed);
    let stems = noise(frames * k * 2, &mut seed);
    let mut m = StemMixer::new(k, RATE);
    let mut c = vec![StemControl::default(); k];
    c[2] = ctl(0.0, true, vec![]);
    m.jump_to(&target(&c));
    m.fade_wet(true, 0);
    let mut out = dry.clone();
    m.process(&mut out, &stems, frames);
    for t in 0..frames {
        for ch in 0..2 {
            let want = dry[t * 2 + ch] as f64 - stems[t * k * 2 + 2 * 2 + ch] as f64;
            assert!((out[t * 2 + ch] as f64 - want).abs() <= 1e-7, "frame {t}");
        }
    }
}

#[test]
fn eq_delta_matches_an_offline_cascade() {
    let mut seed = 4;
    let k = 2;
    let frames = 4800;
    let dry = noise(frames * 2, &mut seed);
    let stems = noise(frames * k * 2, &mut seed);
    let bands = vec![peaking(200.0, 6.0), peaking(3000.0, -4.0)];
    let mut m = StemMixer::new(k, RATE);
    let c = vec![ctl(-2.0, false, bands.clone()), StemControl::default()];
    m.jump_to(&target(&c));
    m.fade_wet(true, 0);
    let mut out = dry.clone();
    m.process(&mut out, &stems, frames);
    let coeffs: Vec<Coeffs> = bands.iter().map(|b| Coeffs::design(b, RATE)).collect();
    let g = 10f64.powf(-2.0 / 20.0);
    for ch in 0..2 {
        let mut st = vec![(0.0f64, 0.0f64); coeffs.len()];
        for t in 0..frames {
            let x = stems[t * k * 2 + ch] as f64;
            let mut y = x;
            for (c, s) in coeffs.iter().zip(st.iter_mut()) {
                let o = c.b0 * y + s.0;
                s.0 = c.b1 * y - c.a1 * o + s.1;
                s.1 = c.b2 * y - c.a2 * o;
                y = o;
            }
            let want = (dry[t * 2 + ch] as f64 + (g * y - x)) as f32;
            assert_eq!(out[t * 2 + ch], want, "frame {t} channel {ch}");
        }
    }
}

#[test]
fn eq_change_crossfades_without_a_step() {
    let k = 1;
    let frames = 48_000;
    let tone: Vec<f32> = (0..frames)
        .flat_map(|t| {
            let v = (0.5 * (std::f64::consts::TAU * 150.0 * t as f64 / RATE).sin()) as f32;
            [v, v]
        })
        .collect();
    let mut m = StemMixer::new(k, RATE);
    m.jump_to(&target(&[ctl(0.0, false, vec![peaking(150.0, -12.0)])]));
    m.fade_wet(true, 0);
    let dry = vec![0.0f32; frames * 2];
    let mut out = dry.clone();
    let block = 480;
    for b in 0..frames / block {
        if b == 50 {
            m.set_target(&target(&[ctl(0.0, false, vec![peaking(150.0, 12.0)])]));
        }
        let r = b * block * 2..(b + 1) * block * 2;
        let mut o = dry[r.clone()].to_vec();
        m.process(&mut o, &tone[r.clone()], block);
        out[r].copy_from_slice(&o);
    }
    // Output = EQ(s) - s: a 150 Hz tone moving from -12 to +12 dB. The
    // largest step between frames stays near the steady-state one.
    let max_step = out
        .chunks(2)
        .collect::<Vec<_>>()
        .windows(2)
        .map(|w| (w[1][0] - w[0][0]).abs())
        .fold(0.0f32, f32::max);
    let steady_peak = 0.5 * (10f32.powf(12.0 / 20.0) - 1.0);
    let steady_step = steady_peak * (std::f32::consts::TAU * 150.0 / RATE as f32);
    assert!(
        max_step < 1.5 * steady_step,
        "step {max_step} against steady {steady_step}"
    );
}

#[test]
fn dry_delay_is_exact_across_blocks_and_changes() {
    let mut seed = 6;
    let total = 10_000;
    let x = noise(total * 2, &mut seed);
    let mut d = DryDelay::new(3000, 2);
    let mut out = vec![0.0f32; total * 2];
    let mut at = 0;
    let mut delay = 1234;
    let sizes = [1, 7, 128, 1024, 4096, 33];
    let mut i = 0;
    while at < total {
        let n = sizes[i % sizes.len()].min(total - at);
        if i == 7 {
            delay = 2999;
        }
        d.process(
            &x[at * 2..(at + n) * 2],
            &mut out[at * 2..(at + n) * 2],
            delay,
        );
        for t in at..at + n {
            let want = if t >= delay { x[(t - delay) * 2] } else { 0.0 };
            assert_eq!(out[t * 2], want, "frame {t} delay {delay}");
        }
        at += n;
        i += 1;
    }
    assert!(!d.quiet(10, 0.0));
    d.clear();
    assert!(d.quiet(3000, 0.0));
}

/// A small LCG for traces.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }

    fn unit(&mut self) -> f64 {
        self.next() as f64 / (1u64 << 31) as f64
    }
}

fn random_control(r: &mut Lcg) -> StemControl {
    let mut c = StemControl::default();
    match r.below(4) {
        0 => {}
        1 => c.gain_db = (r.unit() * 30.0 - 24.0).round(),
        2 => c.muted = true,
        _ => c.gain_db = r.unit() * 12.0 - 6.0,
    }
    for _ in 0..r.below(MAX_STEM_BANDS as u64 + 2) {
        let mut b = peaking(40.0 * 2f64.powf(r.unit() * 9.0), r.unit() * 24.0 - 12.0);
        b.enabled = r.below(5) != 0;
        c.eq.push(b);
    }
    c
}

fn random_stereo(r: &mut Lcg) -> StemStereo {
    let modes = [
        StemCrossfeed::None,
        StemCrossfeed::Bs2bDefault,
        StemCrossfeed::Bs2bChuMoy,
        StemCrossfeed::Bs2bJanMeier,
        StemCrossfeed::Linkwitz,
    ];
    StemStereo {
        width: if r.below(3) == 0 {
            1.0
        } else {
            (r.unit() * 2.0).min(2.0)
        },
        width_shape: if r.below(2) == 0 {
            StereoWidthShape::Flat
        } else {
            StereoWidthShape::AboveBass
        },
        width_corner_hz: 200.0 + r.unit() * 1800.0,
        pan: if r.below(3) == 0 {
            0.0
        } else {
            (r.unit() * 2.0 - 1.0).clamp(-1.0, 1.0)
        },
        crossfeed: modes[r.below(modes.len() as u64) as usize],
    }
}

#[test]
fn random_stereo_and_dynamics_edits_stay_finite_and_return_to_exact() {
    for seed in [31, 32, 33] {
        let k = 4;
        let mut r = Lcg(seed);
        let mut noise_seed = seed;
        let mut m = StemMixer::new(k, RATE);
        m.fade_wet(true, 0);
        let mut controls = vec![StemControl::default(); k];
        for _ in 0..300 {
            if r.below(3) == 0 {
                let s = r.below(k as u64) as usize;
                controls[s] = random_control(&mut r);
                controls[s].stereo = Some(random_stereo(&mut r));
                if r.below(2) == 0 {
                    controls[s].dynamics = Some(StemDynamics {
                        enabled: r.below(4) != 0,
                        threshold_db: -(r.below(60) as f64),
                        ratio: 1.0 + r.below(19) as f64,
                        attack_ms: 0.1 + r.below(200) as f64,
                        release_ms: 5.0 + r.below(2000) as f64,
                        knee_db: r.below(25) as f64,
                        makeup_db: r.below(7) as f64,
                    });
                }
                m.set_target(&target(&controls));
            }
            let n = 1 + r.below(700) as usize;
            let mut out = noise(n * 2, &mut noise_seed);
            let stems = noise(n * k * 2, &mut noise_seed);
            m.process(&mut out, &stems, n);
            assert!(out.iter().all(|v| v.is_finite() && v.abs() < 8.0));
        }
        m.set_target(&MixTarget::NEUTRAL);
        for _ in 0..4 {
            let mut out = noise(4096, &mut noise_seed);
            let stems = noise(2048 * k * 2, &mut noise_seed);
            m.process(&mut out, &stems, 2048);
        }
        assert!(m.is_neutral(), "seed {seed}");
        let dry = noise(512, &mut noise_seed);
        let stems = noise(256 * k * 2, &mut noise_seed);
        let mut out = dry.clone();
        m.process(&mut out, &stems, 256);
        assert_eq!(out, dry);
    }
}

fn comp(
    threshold_db: f64,
    ratio: f64,
    attack_ms: f64,
    release_ms: f64,
    knee_db: f64,
) -> StemDynamics {
    StemDynamics {
        enabled: true,
        threshold_db,
        ratio,
        attack_ms,
        release_ms,
        knee_db,
        makeup_db: 0.0,
    }
}

fn with_dynamics(d: StemDynamics) -> StemControl {
    StemControl {
        dynamics: Some(d),
        ..StemControl::default()
    }
}

#[test]
fn compressor_static_curve_and_knee() {
    let d = DynSection::design(&comp(-20.0, 4.0, 10.0, 100.0, 10.0), RATE).unwrap();
    assert_eq!(d.curve_db(-26.0), 0.0);
    // At the threshold: s · W / 8.
    assert!((d.curve_db(-20.0) - 0.75 * 10.0 / 8.0).abs() < 1e-12);
    // Above the knee: s · (x − T).
    assert!((d.curve_db(-5.0) - 0.75 * 15.0).abs() < 1e-12);
    // The knee meets both lines.
    assert!((d.curve_db(-15.0) - 0.75 * 5.0).abs() < 1e-12);
    // A steady tone settles on the curve.
    let mut m = StemMixer::new(1, RATE);
    m.set_target(&target(&[with_dynamics(comp(-20.0, 4.0, 1.0, 50.0, 0.0))]));
    m.fade_wet(true, 0);
    // A full-scale DC pair, 0 dBFS: 15 dB of reduction.
    let stem = vec![1.0f32; 9600 * 2];
    let mut out = vec![0.0f32; 9600 * 2];
    m.process(&mut out, &stem, 9600);
    let y = 1.0 + f64::from(out[out.len() - 1]);
    assert!((20.0 * y.log10() + 15.0).abs() < 1e-3, "{y}");
}

#[test]
fn bypassed_or_neutral_dynamics_play_bit_for_bit() {
    let mut seed = 43;
    let frames = 2048;
    let dry = noise(frames * 2, &mut seed);
    let stems = noise(frames * 2, &mut seed);
    for d in [
        StemDynamics {
            enabled: false,
            ..comp(-40.0, 8.0, 1.0, 50.0, 0.0)
        },
        comp(-40.0, 1.0, 1.0, 50.0, 0.0),
    ] {
        assert!(d.is_neutral());
        let mut m = StemMixer::new(1, RATE);
        m.set_target(&target(&[with_dynamics(d)]));
        m.fade_wet(true, 0);
        assert!(m.is_neutral());
        assert!(!m.has_dynamics());
        let mut out = dry.clone();
        m.process(&mut out, &stems, frames);
        assert_eq!(out, dry);
        assert_eq!(m.take_gain_reduction(), [None; MAX_STEMS]);
    }
}

fn muted() -> StemControl {
    ctl(0.0, true, vec![])
}

#[test]
fn a_muted_residual_leaves_exactly_the_stems() {
    let mut seed = 51;
    let (k, frames) = (4, 4096);
    let dry = noise(frames * 2, &mut seed);
    let stems = noise(frames * k * 2, &mut seed);
    // Everything but stem 2 muted, the residual too: only stem 2 plays.
    let mut controls = vec![muted(); k];
    controls[2] = StemControl::default();
    let mut m = StemMixer::new(k, RATE);
    m.jump_to(&target(&controls).with_residual(Some(&muted()), true));
    m.fade_wet(true, 0);
    let mut out = dry.clone();
    m.process(&mut out, &stems, frames);
    for t in 0..frames {
        for c in 0..2 {
            let want = stems[t * k * 2 + 2 * 2 + c];
            assert!((out[t * 2 + c] - want).abs() < 2e-7, "frame {t}");
        }
    }
    // The residual at a level: x + (g − 1)(x − Σ s).
    let mut m = StemMixer::new(k, RATE);
    let half = StemControl {
        gain_db: -6.0,
        ..StemControl::default()
    };
    m.jump_to(&MixTarget::NEUTRAL.with_residual(Some(&half), false));
    m.fade_wet(true, 0);
    assert!(!m.is_neutral());
    let mut out = dry.clone();
    m.process(&mut out, &stems, frames);
    let g = 10f64.powf(-6.0 / 20.0);
    for t in 0..frames {
        let sum: f64 = (0..k).map(|j| f64::from(stems[t * k * 2 + j * 2])).sum();
        let x = f64::from(dry[t * 2]);
        let want = (x + (g - 1.0) * (x - sum)) as f32;
        assert_eq!(out[t * 2], want);
    }
}

#[test]
fn a_dry_fallback_stays_bit_identical() {
    // The residual unchanged and the fallback dry: the same samples as a
    // mix that never had them.
    let mut seed = 53;
    let (k, frames) = (4, 2048);
    let dry = noise(frames * 2, &mut seed);
    let stems = noise(frames * k * 2, &mut seed);
    let controls = [
        ctl(-3.0, false, vec![peaking(500.0, 4.0)]),
        muted(),
        ctl(2.0, false, vec![]),
        StemControl::default(),
    ];
    let mut a = StemMixer::new(k, RATE);
    let mut b = StemMixer::new(k, RATE);
    a.set_target(&target(&controls));
    b.set_target(&target(&controls).with_residual(Some(&StemControl::default()), false));
    for m in [&mut a, &mut b] {
        m.fade_wet(true, 300);
    }
    let (mut oa, mut ob) = (dry.clone(), dry.clone());
    a.process(&mut oa, &stems, frames - 100);
    b.process(&mut ob, &stems, frames - 100);
    assert_eq!(oa, ob);
}

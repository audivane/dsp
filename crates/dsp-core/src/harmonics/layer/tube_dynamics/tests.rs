//! Unit tests of the tube dynamics core and stage.

use super::*;
use crate::harmonics::HarmonicsAnalysisConfig;
use crate::{Stage, math::db::lin_to_db};
use audivane_protocol::{
    ChebyshevLayer, HARMONICS_DEFAULT_SIGNS, HarmonicSign, HarmonicsLayer, HarmonicsTilt,
    OrderTilt, TiltShelf,
};
use std::f64::consts::PI;

const P: HarmonicSign = HarmonicSign::Positive;
const N: HarmonicSign = HarmonicSign::Negative;

fn layer(levels: [Option<f64>; 8], signs: [HarmonicSign; 8]) -> ChebyshevLayer {
    ChebyshevLayer {
        enabled: true,
        preset: None,
        levels_db: levels,
        signs,
        invert_even: false,
        drive_db: 0.0,
        amount: 1.0,
        tilt: None,
        sag: None,
        shared_supply: None,
        bias: None,
        load_law: None,
        clip: None,
        crossover: None,
    }
}

fn preset_layer(id: &str) -> ChebyshevLayer {
    match &HarmonicsAnalysisConfig::from_preset(id).unwrap().layers[0] {
        HarmonicsLayer::Chebyshev(l) => l.clone(),
        _ => panic!("{id} is not a Chebyshev preset"),
    }
}

fn off_sag() -> SagConfig {
    SagConfig {
        depth_db: 0.0,
        ..SagConfig::default()
    }
}

fn off_bias() -> BiasConfig {
    BiasConfig {
        depth: 0.0,
        ..BiasConfig::default()
    }
}

fn sag(depth_db: f64, attack_ms: f64, release_ms: f64) -> SagConfig {
    SagConfig {
        depth_db,
        attack_ms,
        release_ms,
        ..SagConfig::default()
    }
}

fn bias(depth: f64, attack_ms: f64, release_ms: f64) -> BiasConfig {
    BiasConfig {
        depth,
        attack_ms,
        release_ms,
        fixed: false,
        push_pull: false,
    }
}

fn config(l: &ChebyshevLayer, s: SagConfig, b: BiasConfig) -> TubeDynamicsConfig {
    TubeDynamicsConfig::from_layer(l, true, s, b).unwrap()
}

/// Layers with strong terms, including high orders and mixed signs.
fn strong_layers() -> Vec<ChebyshevLayer> {
    vec![
        layer([Some(-20.0); 8], [P, N, N, P, N, P, P, N]),
        layer([Some(-20.0); 8], [N; 8]),
        layer([Some(-20.0); 8], [P; 8]),
        layer(
            [Some(-20.0), Some(-20.0), None, None, None, None, None, None],
            HARMONICS_DEFAULT_SIGNS,
        ),
        layer(
            [None, None, None, None, Some(-20.0), None, Some(-20.0), None],
            [P, P, P, P, N, P, P, P],
        ),
        preset_layer("se_triode_high_mu"),
        preset_layer("pentode"),
    ]
}

/// Process `buf` in odd block sizes.
fn run(stage: &mut dyn Stage, buf: &mut [f64]) {
    let mut i = 0;
    let mut b = 1;
    while i < buf.len() {
        let e = (i + b).min(buf.len());
        stage.process(&mut [&mut buf[i..e]]);
        i = e;
        b = b % 1021 + 31;
    }
}

fn peak(buf: &[f64]) -> f64 {
    buf.iter().fold(0.0_f64, |m, x| m.max(x.abs()))
}

fn db(v: f64) -> f64 {
    lin_to_db(v)
}

fn silence(rate: f64, seconds: f64) -> impl Iterator<Item = f64> {
    std::iter::repeat_n(0.0, (seconds * rate) as usize)
}

/// Adversarial inputs for the bound, at `rate`, with envelope times of
/// the config.
fn adversarial(rate: f64, cfg: &TubeDynamicsConfig) -> Vec<Vec<f64>> {
    let t = |ms: f64| ms * 1e-3;
    let (sa, sr) = (t(cfg.sag.attack_ms), t(cfg.sag.release_ms));
    let (ba, br) = (t(cfg.bias.attack_ms), t(cfg.bias.release_ms));
    let mut out = Vec::new();
    // Bursts after silence.
    let mut v: Vec<f64> = silence(rate, 0.2).collect();
    for f in [1_000.0, 100.0, 5_000.0] {
        v.extend(sine(rate, f, 1.0, 0.05));
        v.extend(silence(rate, 0.1));
    }
    out.push(v);
    // Sustained full scale, then silence, then a full-scale spike and a
    // full-scale low tone.
    let hold = (5.0 * ba.max(sa)).min(3.0);
    let mut v: Vec<f64> = sine(rate, 1_000.0, 1.0, hold).collect();
    v.extend(silence(rate, (3.0 * sr).min(1.0)));
    v.extend([1.0, -1.0, 1.0]);
    v.extend(sine(rate, 40.0, 1.0, 0.1));
    v.extend(std::iter::repeat_n(-1.0, 200));
    out.push(v);
    // Loud and quiet in turn at the envelopes' time scales.
    for (on, off) in [(sa, sr), (ba, br), (sr, sa)] {
        let (on, off) = (on.min(0.5), off.min(0.5));
        let mut v = Vec::new();
        for _ in 0..4 {
            v.extend(sine(rate, 700.0, 1.0, on));
            v.extend(sine(rate, 700.0, 0.03, off));
        }
        out.push(v);
    }
    // Sines 20 Hz to 20 kHz at full scale.
    let mut v = Vec::new();
    for f in [20.0, 50.0, 200.0, 1_000.0, 5_000.0, 12_000.0, 20_000.0] {
        if f < 0.45 * rate {
            v.extend(sine(rate, f, 1.0, 0.15));
        }
    }
    out.push(v);
    out
}

fn shelves(low: (f64, f64), high: (f64, f64), low_even: bool) -> HarmonicsTilt {
    HarmonicsTilt {
        low: TiltShelf {
            hz: low.0,
            db: low.1,
            slope: None,
        },
        high: TiltShelf {
            hz: high.0,
            db: high.1,
            slope: None,
        },
        low_even,
        ..HarmonicsTilt::default()
    }
}

/// Tilted curves: the two tilted presets, a hot curve with strong
/// shelves on every order, and one with mixed signs and a per-order
/// override.
fn tilted_layers() -> Vec<ChebyshevLayer> {
    let mut hot = layer(
        [
            Some(-30.0),
            Some(-36.0),
            Some(-50.0),
            Some(-55.0),
            None,
            None,
            None,
            None,
        ],
        HARMONICS_DEFAULT_SIGNS,
    );
    hot.tilt = Some(Box::new(shelves((100.0, 12.0), (2_000.0, 12.0), true)));
    let mut mixed = layer([Some(-26.0); 8], [P, N, N, P, N, P, P, N]);
    let mut t = shelves((60.0, 24.0), (1_000.0, 24.0), false);
    t.orders[1] = Some(OrderTilt {
        low: TiltShelf::new(2_000.0, -24.0),
        high: TiltShelf::new(200.0, 0.0),
    });
    mixed.tilt = Some(Box::new(t));
    vec![
        preset_layer("pp_pentode_feedback"),
        preset_layer("solid_state_feedback"),
        hot,
        mixed,
    ]
}

/// [`adversarial`] plus sign flips after settling (the envelopes up on
/// one sign, then the other at full scale).
fn tilted_adversarial(rate: f64, cfg: &TubeDynamicsConfig) -> Vec<Vec<f64>> {
    let mut out = adversarial(rate, cfg);
    let hold = (5.0 * cfg.bias.attack_ms.max(cfg.sag.attack_ms) * 1e-3).clamp(0.05, 1.0);
    for (from, to) in [(1.0, -1.0), (-1.0, 1.0), (1.0, 0.0), (0.8, -1.0)] {
        let mut v = vec![from; (hold * rate) as usize];
        v.extend(std::iter::repeat_n(to, (0.02 * rate) as usize));
        v.extend(std::iter::repeat_n(from, 64));
        out.push(v);
    }
    out
}

/// Tilted layers through the envelope range, with and without the DC
/// blocker, at both rate extremes: no adversarial input reaches past
/// full scale. One thread per layer and envelope pair.
#[test]
fn tilted_output_stays_within_full_scale_over_the_envelope_range() {
    let envelopes = [
        (sag(6.0, 0.1, 1.0), bias(0.25, 0.1, 5.0)),
        (sag(6.0, 0.1, 1.0), bias(-0.25, 0.1, 5.0)),
        (sag(3.0, 20.0, 200.0), bias(0.1, 300.0, 2_000.0)),
        (off_sag(), bias(-0.25, 30.0, 200.0)),
        (sag(3.0, 10.0, 100.0), off_bias()),
        (
            sag(6.0, 0.1, 1.0),
            BiasConfig {
                push_pull: true,
                ..bias(-0.25, 0.1, 5.0)
            },
        ),
    ];
    let layers = tilted_layers();
    let closest = std::thread::scope(|scope| {
        let runs: Vec<_> = layers
            .iter()
            .flat_map(|l| envelopes.iter().map(move |&e| (l, e)))
            .map(|(l, (s, b))| {
                scope.spawn(move || {
                    let mut closest: f64 = 0.0;
                    for dc_block in [true, false] {
                        let cfg = TubeDynamicsConfig::from_layer(l, dc_block, s, b).unwrap();
                        for rate in [44_100.0, 768_000.0] {
                            let st = TubeDynamics::try_new(&cfg, rate, 1).unwrap();
                            for (i, mut v) in tilted_adversarial(rate, &cfg).into_iter().enumerate()
                            {
                                let mut st = st.clone();
                                run(&mut st, &mut v);
                                let p = peak(&v);
                                assert!(
                                    p <= 1.0,
                                    "{:?} {s:?} {b:?} {dc_block} {rate}: signal {i} peak {p}",
                                    l.levels_db
                                );
                                closest = closest.max(p);
                            }
                        }
                    }
                    closest
                })
            })
            .collect();
        runs.into_iter()
            .map(|r| r.join().unwrap())
            .fold(0.0_f64, f64::max)
    });
    eprintln!("closest to the bound: {:.2} dB under", -db(closest));
}

fn sine(rate: f64, freq: f64, amp: f64, seconds: f64) -> impl Iterator<Item = f64> {
    let n = (seconds * rate) as usize;
    (0..n).map(move |i| amp * (2.0 * PI * freq * i as f64 / rate).sin())
}

#[test]
fn envelopes_follow_their_time_constants_at_any_rate() {
    let l = preset_layer("se_triode_high_mu");
    let cfg = config(&l, sag(2.0, 10.0, 100.0), bias(0.1, 200.0, 1_000.0));
    let one_minus_inv_e = 1.0 - (-1.0_f64).exp();
    for rate in [44_100.0, 768_000.0] {
        let mut st = TubeDynamics::try_new(&cfg, rate, 1).unwrap();
        let at = |ms: f64| (ms * 1e-3 * rate).round() as usize;
        // Full-scale square (|x| = 1) from silence.
        let mut n = 0;
        let mut seen = (0.0, 0.0);
        while n < at(1_500.0) {
            let mut s = [if n % 2 == 0 { 1.0 } else { -1.0 }];
            st.process(&mut [&mut s]);
            n += 1;
            if n == at(10.0) {
                seen.0 = st.envelopes(0).0;
            }
            if n == at(200.0) {
                seen.1 = st.envelopes(0).1;
            }
        }
        assert!(
            (seen.0 - one_minus_inv_e).abs() < 1e-3,
            "{rate}: sag attack {}",
            seen.0
        );
        assert!(
            (seen.1 - one_minus_inv_e).abs() < 1e-3,
            "{rate}: bias attack {}",
            seen.1
        );
        let (s0, b0) = st.envelopes(0);
        // Release into silence.
        let mut n = 0;
        while n < at(1_000.0) {
            let mut s = [0.0];
            st.process(&mut [&mut s]);
            n += 1;
            if n == at(100.0) {
                seen.0 = st.envelopes(0).0 / s0;
            }
        }
        seen.1 = st.envelopes(0).1 / b0;
        let inv_e = (-1.0_f64).exp();
        assert!(
            (seen.0 - inv_e).abs() < 1e-3,
            "{rate}: sag release {}",
            seen.0
        );
        assert!(
            (seen.1 - inv_e).abs() < 1e-3,
            "{rate}: bias release {}",
            seen.1
        );
    }
}

/// Advance one constant segment, preserving single-sample callbacks, and
/// return peak output and the largest remainder `|y/s − L x|`.
fn advance_constant(st: &mut TubeDynamics, x: f64, frames: usize) -> (f64, f64) {
    let s = st.scale();
    let l = st.core.small_signal;
    let mut rem: f64 = 0.0;
    let mut peak: f64 = 0.0;
    for _ in 0..frames {
        let mut v = [x];
        st.process(&mut [&mut v]);
        rem = rem.max((v[0] / s - l * x).abs());
        peak = peak.max(v[0].abs());
    }
    (peak, rem)
}

#[test]
fn worst_settle_then_step_stays_within_the_bound_and_comes_close() {
    let rate = 48_000.0;
    let grid: Vec<f64> = (0..=16).map(|i| -1.0 + i as f64 / 8.0).collect();
    let mut tightest: f64 = 0.0;
    for l in strong_layers() {
        for b in [0.25, -0.25] {
            // Fast bias and sag release, a sag attack that settles within
            // the 0.1 s settle: the rail sags fully before a step (the
            // curve driven its furthest), and the pause brings the rail
            // back to idle with the bias still up, so a step then reaches
            // b + u at the edge of the range.
            let cfg = config(&l, sag(6.0, 5.0, 0.5), bias(b, 0.1, 50.0));
            let st = TubeDynamics::try_new(&cfg, rate, 1).unwrap();
            // The bias's budget is over the curve under the rail alone
            // (a sagging rail drives the curve harder: its own cost).
            let fixed = TubeDynamics::try_new(&config(&l, sag(6.0, 5.0, 0.5), off_bias()), rate, 1)
                .unwrap()
                .peak_trim_db();
            let (_, _, r) = st.split();
            let mut best: f64 = 0.0;
            for &x0 in &grid {
                // Each final step gets the exact original settled state and
                // prefix remainder, with no replay of that common history.
                let mut settled = st.clone();
                let (_, settle_rem) = advance_constant(&mut settled, x0, 4_800);
                for pause in [0, 240] {
                    let mut paused = settled.clone();
                    let (_, pause_rem) = advance_constant(&mut paused, 0.0, pause);
                    for &x1 in &grid {
                        let (p, step_rem) = advance_constant(&mut paused.clone(), x1, 64);
                        let rem = settle_rem.max(pause_rem).max(step_rem);
                        assert!(
                            p <= 1.0,
                            "{l:?} b {b}: {x0} -> {x1} (pause {pause}) peak {p}"
                        );
                        assert!(rem <= r, "{l:?} b {b}: remainder {rem} > R {r}");
                        best = best.max(p);
                    }
                }
            }
            tightest = tightest.max(best);
            eprintln!(
                "trim {:6.2} dB (static {fixed:6.2}), reach {:+.3}, worst step peak {best:.4} ({:?}, b {b})",
                st.peak_trim_db(),
                st.bias_reach(),
                &l.levels_db[..3]
            );
            assert!(st.peak_trim_db() >= fixed.min(0.0) - BIAS_BOUND_BUDGET_DB - 1e-9);
        }
    }
    // The certification is not wildly conservative (the rail's cells and
    // the held argument's slope margin leave a few percent).
    assert!(tightest > 0.95, "{tightest}");
}

#[test]
fn silence_is_exact_zero_while_the_bias_decays_and_no_state_goes_subnormal() {
    let rate = 44_100.0;
    let l = layer(
        [
            Some(-20.0),
            Some(-20.0),
            Some(-30.0),
            None,
            None,
            None,
            None,
            None,
        ],
        HARMONICS_DEFAULT_SIGNS,
    );
    for dc_block in [false, true] {
        let cfg = TubeDynamicsConfig::from_layer(
            &l,
            dc_block,
            sag(3.0, 1.0, 10.0),
            bias(0.25, 1.0, 20.0),
        )
        .unwrap();
        let mut st = TubeDynamics::try_new(&cfg, rate, 1).unwrap();
        let mut v: Vec<f64> = sine(rate, 200.0, 1.0, 0.3).collect();
        st.process(&mut [&mut v]);
        assert!(st.bias_reach() > 0.0);
        assert!(st.operating_point(0).1 > 0.8 * st.bias_reach());
        for i in 0..(8.0 * rate) as usize {
            let mut x = [0.0];
            st.process(&mut [&mut x]);
            let s = st.state[0];
            for (name, v) in [("sag", s.sag), ("bias", s.bias), ("dc", s.dc_z1)] {
                assert!(!v.is_subnormal(), "{name} subnormal at {i}: {v:e}");
            }
            if !dc_block {
                // b moves (decays) while the output stays exactly 0.
                assert_eq!(x[0], 0.0, "sample {i}");
            }
        }
        assert_eq!(st.state[0], DynamicsState::default());
        let mut x = [0.0];
        st.process(&mut [&mut x]);
        assert_eq!(x[0], 0.0);
    }
}

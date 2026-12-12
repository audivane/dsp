//! The tape machine against its physics: the playback gap at every
//! rate, the drive follow's makeup, and the formulation's datasheet
//! figures.
use super::super::calibration::MOL_H3_DB;
use super::super::*;
use std::f64::consts::TAU;

/// A machine at `ips` with `gap_um`, flat otherwise.
fn machine(ips: f64, gap_um: f64) -> TapeMachine {
    TapeMachine {
        speed_ips: ips,
        eq: if ips == 30.0 {
            audivane_protocol::TapeEq::Aes
        } else {
            audivane_protocol::TapeEq::Iec
        },
        gap_um,
        ..TapeMachine::default()
    }
}

fn preset(id: &str) -> HysteresisConfig {
    let p = audivane_protocol::harmonics_preset(id).unwrap();
    let audivane_protocol::HarmonicsLayer::Hysteresis(l) = &p.layer else {
        panic!("{id} is a tape preset")
    };
    HysteresisConfig::from(l)
}

#[test]
fn tape_series_edge_follows_the_model_through_overload() {
    let rate = 48_000.0;
    let edge = 0.125;
    let core = HysteresisCore::try_new(&preset("tape_master"), rate).unwrap();
    let mut extended = core.clone();
    assert_eq!(extended.enable_series_input(edge), Some(0.0));
    // The same calibrated Jiles-Atherton machine with the numerical
    // guards widened to expose its reference response above 0 dBFS.
    let mut reference = core;
    reference.m_star = 1.0;
    reference.d_max = f64::INFINITY;
    reference.y_max = f64::INFINITY;
    reference.q_max = f64::INFINITY;
    for hz in [40.0, 1_000.0, 10_000.0] {
        let mut actual = ChannelState::default();
        let mut expected = ChannelState::default();
        let mut err = 0.0_f64;
        for i in 0..12_000 {
            let x = if i < 9_600 {
                (1.0 + edge) * (TAU * hz * i as f64 / rate).sin()
            } else {
                0.0
            };
            let p = extended.tick(&mut actual, x);
            let q = reference.tick(&mut expected, x);
            err = err.max((p - q).abs());
        }
        assert!(err < 1e-8, "{hz} Hz: guard changed the response by {err}");
    }
}

/// Amplitude of the `f` Hz component of `y` (least squares over the
/// whole of it).
fn amplitude(y: &[f64], f: f64, rate: f64) -> f64 {
    let w = 2.0 * PI * f / rate;
    let (mut cc, mut ss, mut cs, mut yc, mut ys) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for (i, &v) in y.iter().enumerate() {
        let (s, c) = (w * i as f64).sin_cos();
        cc += c * c;
        ss += s * s;
        cs += c * s;
        yc += v * c;
        ys += v * s;
    }
    let det = cc * ss - cs * cs;
    let a = (yc * ss - ys * cs) / det;
    let b = (ys * cc - yc * cs) / det;
    a.hypot(b)
}

/// The layer's small-signal gain at `f` (a -60 dBFS tone through the
/// whole path, its output `x_d + p`).
fn small_signal_gain(core: &HysteresisCore, f: f64, rate: f64) -> f64 {
    let amp = 1e-3;
    let settle = core.latency() + (0.01 * rate) as usize;
    let n = (0.02 * rate) as usize;
    let mut st = ChannelState::default();
    let mut out = Vec::with_capacity(n);
    for i in 0..settle + n {
        let x = amp * (2.0 * PI * f * i as f64 / rate).sin();
        let (p, xd) = core.tick_parts(&mut st, x);
        if i >= settle {
            out.push(xd + p);
        }
    }
    amplitude(&out, f, rate) / amp
}

#[test]
fn the_playback_gap_loss_holds_at_every_rate() {
    // 3.75 ips, 10 um: the first null at 9.525 kHz, the aperture 4.6
    // samples at 44.1 kHz and 81 at 768 kHz.
    let (ips, gap) = (3.75, 10.0);
    let cfg = HysteresisConfig {
        machine: Some(machine(ips, gap)),
        ..preset("tape_slow")
    };
    let null = ips * 0.0254 / (gap * 1e-6);
    for rate in [44_100.0, 96_000.0, 192_000.0, 384_000.0, 768_000.0] {
        let core = HysteresisCore::try_new(&cfg, rate).unwrap();
        let depth = lin_to_db(small_signal_gain(&core, null, rate));
        assert!(
            depth < -35.0,
            "{rate}: the null at {null:.0} Hz is only {depth:.1} dB"
        );
        // The main lobe closely; the second lobe (15 dB down) loosely.
        for (f, tol) in [
            (1_000.0, 0.15),
            (4_000.0, 0.15),
            (7_000.0, 0.15),
            (12_000.0, 1.5),
            (16_000.0, 3.0),
        ] {
            let x = PI * gap * 1e-6 * f / (ips * 0.0254);
            let want = lin_to_db((x.sin() / x).abs());
            let got = lin_to_db(small_signal_gain(&core, f, rate));
            assert!(
                (got - want).abs() < tol,
                "{rate}: {f} Hz {got:.2} dB, the gap gives {want:.2}"
            );
        }
    }
}

#[test]
fn a_volume_drop_does_not_lift_the_playback_tail() {
    // tape_slow after the pot: -40 dBFS 20 Hz, then silence with the
    // volume 80 dB down (the core driven 80 dB softer, its residual made
    // up by 80 dB). The playback's head-bump high-pass still rings: its
    // tail is the same as held at unity (it was lifted by the makeup).
    // The core's own memory (its remanence relaxing once the tone stops)
    // is made up with the residual, so the whole layer's tail is only
    // bounded.
    let rate = 96_000.0;
    let tail = |cfg: &HysteresisConfig, drop: f64| {
        let core = HysteresisCore::try_new(cfg, rate).unwrap();
        let mut st = ChannelState::default();
        let on = (0.5 * rate) as usize;
        let mut peak = 0.0_f64;
        for i in 0..on + (0.15 * rate) as usize {
            let (x, g) = if i < on {
                (0.01 * (2.0 * PI * 20.0 * i as f64 / rate).sin(), 1.0)
            } else {
                (0.0, drop)
            };
            let y = core.tick_held(&mut st, x, g, 1.0 / g);
            if i >= on + (0.1 * rate) as usize {
                peak = peak.max(y.abs());
            }
        }
        lin_to_db(peak)
    };
    let playback = HysteresisConfig {
        amount: 0.0,
        ..preset("tape_slow")
    };
    let (held, dropped) = (tail(&playback, 1.0), tail(&playback, 1e-4));
    assert!(
        held > -120.0 && (dropped - held).abs() < 0.1,
        "the playback's tail 100-150 ms after the drop peaks at {dropped:.1} dBFS against {held:.1} held"
    );
    let whole = tail(&preset("tape_slow"), 1e-4);
    assert!(
        whole < -50.0,
        "the layer's tail after the drop: {whole:.1} dBFS"
    );
}

/// Steady output of `core` at `f`, level `db`: `(fundamental dB, H3
/// dBc)`.
fn tone(core: &HysteresisCore, f: f64, db: f64, rate: f64) -> (f64, f64) {
    let amp = db_to_lin(db);
    let settle = (0.05 * rate) as usize;
    let n = (rate / f * (0.02 * f).round()) as usize;
    let mut st = ChannelState::default();
    let mut out = Vec::with_capacity(n);
    for i in 0..settle + n {
        let x = amp * (2.0 * PI * f * i as f64 / rate).sin();
        let (p, xd) = core.tick_parts(&mut st, x);
        if i >= settle {
            out.push(xd + p);
        }
    }
    let h1 = amplitude(&out, f, rate);
    (
        lin_to_db(h1),
        lin_to_db(amplitude(&out, 3.0 * f, rate) / h1),
    )
}

#[test]
fn a_tape_tail_settles_to_exact_zero() {
    // Loud noise, then silence: every tape preset's output reaches
    // exact zero once its slowest pole has decayed (about 2 s; 4 s with
    // the 3.75 ips bump's 3 Hz high-pass), with no floor: neither the
    // gap's running sum nor the playback sections' flush may hold one.
    let cases: Vec<(&str, f64)> = ["tape_master", "tape_studio", "tape_vintage", "tape_slow"]
        .iter()
        .flat_map(|&id| [(id, 44_100.0), (id, 96_000.0)])
        .collect();
    let tails = crate::harmonics::readouts::sim::par_map(&cases, usize::MAX, |&(id, rate)| {
        let core = HysteresisCore::try_new(&preset(id), rate).unwrap();
        let mut st = ChannelState::default();
        let mut r: u64 = 12_345;
        let (loud, quiet) = ((0.25 * rate) as usize, (8.0 * rate) as usize);
        let mut last = 0;
        for i in 0..loud + quiet {
            let x = if i < loud {
                r = r
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                ((r >> 11) as f64 / (1u64 << 53) as f64 - 0.5) * 1.6
            } else {
                0.0
            };
            let y = core.tick(&mut st, x);
            if y != 0.0 {
                last = i;
            }
        }
        (last.saturating_sub(loud)) as f64 / rate
    });
    for (&(id, rate), tail) in cases.iter().zip(tails) {
        assert!(tail < 5.0, "{id} at {rate}: the tail lasts {tail:.2} s");
    }
}

/// How far a level sweep's 10 kHz peak (SOL) sits under the 1 kHz MOL
/// (3 % H3), dB, on `core` driven so both lie inside full scale.
fn sol_gap(core: &HysteresisCore, rate: f64) -> f64 {
    let (mut lo, mut hi) = (-40.0, 0.0);
    for _ in 0..30 {
        let mid = 0.5 * (lo + hi);
        if tone(core, 1_000.0, mid, rate).1 < MOL_H3_DB {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let mol = tone(core, 1_000.0, 0.5 * (lo + hi), rate).0;
    let mut peak = f64::NEG_INFINITY;
    for k in 0..=160 {
        let y = tone(core, 10_000.0, -40.0 + 0.25 * f64::from(k), rate).0;
        if y < peak {
            break;
        }
        peak = y;
    }
    mol - peak
}

#[test]
fn the_formulation_meets_its_datasheet_mol_and_sol() {
    // Level sweeps of steady tones through the layer as it runs, on an
    // aligned machine without bump or gap, driven so MOL sits about
    // 11 dB under full scale: at 15 ips IEC the fit's gap; the
    // mastering formulation at 15 and 7.5 ips NAB as its datasheet has
    // it (MOL 12.5 / 10 dB, SOL 10.5 / 0.5 dB re 320 nWb/m), studio
    // tape's (12 / 7.5 and 12 / 1), and mastering at 30 ips AES. The
    // fit's single tone sits about half a dB off the running layer (the
    // core's harmonics lift the frequency the loss's band follows).
    use audivane_protocol::TapeEq::{Aes, Iec, Nab};
    let rate = 96_000.0;
    let cases = [
        ("tape_master", 4.5, 15.0, Iec, 4.5, 0.75),
        ("tape_studio", 2.5, 15.0, Iec, 2.5, 0.75),
        ("tape_vintage", -2.0, 15.0, Iec, -2.0, 0.75),
        ("tape_master", 4.5, 15.0, Nab, 2.0, 1.0),
        // 7.5 ips mastering: about 1.5 dB less gap than its sheet.
        ("tape_master", 4.5, 7.5, Nab, 9.5, 2.0),
        ("tape_studio", 2.5, 15.0, Nab, 0.0, 1.0),
        ("tape_studio", 2.5, 7.5, Nab, 6.5, 1.0),
        // 30 ips AES peaks a little over MOL, about 2 dB short of its
        // datasheet (a known limitation: less saturation, not more).
        ("tape_master", 4.5, 30.0, Aes, 1.5, 2.5),
    ];
    let got = crate::harmonics::readouts::sim::par_map(
        &cases,
        usize::MAX,
        |&(id, gap, ips, eq, _, _)| {
            let cfg = HysteresisConfig {
                target_h3_db: -16.0,
                asymmetry: 0.0,
                bass_eq: None,
                machine: Some(TapeMachine {
                    speed_ips: ips,
                    eq,
                    sol_gap_db: gap,
                    head_bump_db: 0.0,
                    gap_um: 0.0,
                    bias_db: 0.0,
                    ..TapeMachine::default()
                }),
                ..preset(id)
            };
            sol_gap(&HysteresisCore::try_new(&cfg, rate).unwrap(), rate)
        },
    );
    for (&(id, gap, ips, eq, want, tol), got) in cases.iter().zip(got) {
        assert!(
            (got - want).abs() < tol,
            "{id} loop, gap {gap} at {ips} ips {eq:?}: SOL {got:.2} dB under MOL, the datasheet {want}"
        );
    }
}

#[test]
fn the_treble_compresses_as_real_tape_does() {
    // At 44.1 and 96 kHz: mastering tape's 10 kHz at MOL compresses
    // about 4.5 to 5 dB (its manufacturer's 15 ips sweep, at IEC), and
    // driven to 3 % H3 at 1 kHz the measured decks' 4 kHz H3 (7.5 ips
    // -33.7 dBc, 3.75 ips -30.4), H3 about flat with frequency.
    let rates = [44_100.0, 96_000.0];
    let comp = crate::harmonics::readouts::sim::par_map(&rates, usize::MAX, |&rate| {
        let core = HysteresisCore::try_new(&preset("tape_master"), rate).unwrap();
        tone(&core, 10_000.0, -20.0, rate).0 + 20.0 - tone(&core, 10_000.0, 0.0, rate).0
    });
    for (rate, c) in rates.iter().zip(comp) {
        assert!(
            (3.5..=6.0).contains(&c),
            "{rate}: tape_master's 10 kHz compresses {c:.2} dB at MOL"
        );
    }
    // The measured decks (Aalto: 7.5 ips Maxell, 3.75 ips Scotch) driven
    // to 3 % H3 at 1 kHz, a full-scale tone against -20 dBFS: 1 and
    // 2 kHz within 1.5 dB of theirs, 4 and 6.3 kHz in their measured
    // range (3 to 10 dB, a dB either side), the loss rising with
    // frequency; H3 at 4 kHz near the 1 kHz level (the deck's 4 kHz
    // figure carries its EQ and the study's 1.5 dB error bar).
    let decks = [
        ("tape_vintage", 44_100.0, [0.2, 1.4, 3.0, 3.1], -33.7),
        ("tape_vintage", 96_000.0, [0.2, 1.4, 3.0, 3.1], -33.7),
        ("tape_slow", 44_100.0, [0.8, 1.4, 4.9, 10.0], -30.4),
        ("tape_slow", 96_000.0, [0.8, 1.4, 4.9, 10.0], -30.4),
    ];
    let freqs = [1_000.0, 2_000.0, 4_000.0, 6_300.0];
    let got = crate::harmonics::readouts::sim::par_map(&decks, usize::MAX, |&(id, rate, _, _)| {
        let cfg = HysteresisConfig {
            target_h3_db: MOL_H3_DB,
            ..preset(id)
        };
        let core = HysteresisCore::try_new(&cfg, rate).unwrap();
        let comp =
            freqs.map(|f| tone(&core, f, -20.0, rate).0 + 20.0 - tone(&core, f, 0.0, rate).0);
        let h3 = (
            tone(&core, 4_000.0, 0.0, rate).1,
            tone(&core, 1_000.0, 0.0, rate).1,
        );
        (comp, h3)
    });
    for (&(id, rate, deck, deck_h3), (comp, (h4k, h1k))) in decks.iter().zip(got) {
        let what = format!("{id} at {rate}: {comp:.2?} dB at {freqs:?} Hz, the deck {deck:?}");
        assert!((0..2).all(|i| (comp[i] - deck[i]).abs() <= 1.5), "{what}");
        assert!((2..4).all(|i| (2.0..=11.0).contains(&comp[i])), "{what}");
        assert!(
            comp[0] < comp[1] && comp[1] < comp[2] && comp[2] < comp[3] + 0.5,
            "{what}"
        );
        assert!(
            (h4k - deck_h3).abs() < 3.5 && (h4k - h1k).abs() < 2.0,
            "{id} at {rate}: 4 kHz H3 {h4k:.1} dBc (1 kHz {h1k:.1}), the deck's {deck_h3}"
        );
    }
}

#[test]
fn a_loud_treble_tone_leaves_the_mids() {
    // Self-erasure is per wavelength: a -2 dBFS 10 kHz tone takes at
    // most about a dB from a -14 dBFS tone at 1 or 2 kHz (the core's
    // own share included), at 15, 7.5 and 3.75 ips.
    let cases: Vec<(&str, f64)> = ["tape_master", "tape_vintage", "tape_slow"]
        .iter()
        .flat_map(|&id| [(id, 1_000.0), (id, 2_000.0)])
        .collect();
    let rate = 96_000.0;
    let dips = crate::harmonics::readouts::sim::par_map(&cases, usize::MAX, |&(id, f)| {
        let core = HysteresisCore::try_new(&preset(id), rate).unwrap();
        let run = |loud: f64| {
            let mut st = ChannelState::default();
            let n = (0.3 * rate) as usize;
            let out: Vec<f64> = (0..n)
                .map(|i| {
                    let t = i as f64 / rate;
                    let x = 0.2 * (2.0 * PI * f * t).sin() + loud * (2.0 * PI * 10_000.0 * t).sin();
                    let (p, xd) = core.tick_parts(&mut st, x);
                    xd + p
                })
                .collect();
            amplitude(&out[n / 3..], f, rate)
        };
        lin_to_db(run(0.79) / run(0.0))
    });
    for (&(id, f), dip) in cases.iter().zip(dips) {
        assert!(
            dip > -1.0,
            "{id}: a loud 10 kHz takes {dip:.2} dB from {f} Hz"
        );
    }
}

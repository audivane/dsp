//! The tape machine against its physics: the playback gap at every
//! rate, the drive follow's makeup, and the formulation's datasheet
//! figures.
use super::super::*;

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

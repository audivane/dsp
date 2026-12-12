use super::*;
use audivane_protocol::circuit::{
    MOSFET_FOLLOWER_REFERENCE, MosfetFollowerCircuit, OutputCoupling,
};

fn load8() -> Load {
    Load::new(&ImpedanceCurve {
        name: "8 ohm".into(),
        points: [10.0, 1000.0, 100_000.0]
            .iter()
            .map(|&hz| ImpedancePoint {
                hz,
                ohm: 8.0,
                deg: Some(0.0),
            })
            .collect(),
    })
}

/// The settled point, against the study's report: K_n 1.645 A/V^2
/// (3.699 S, V_gs 5.081 V), R_d 2577, R_s 511, gate bias -14.25 V, Cgd
/// at idle 216 pF, the sink 1.99 A, out DC 0.002 V.
#[test]
fn operating_points_settle_where_the_values_say() {
    for (name, c) in [
        ("se", MOSFET_FOLLOWER_REFERENCE),
        (
            "cap",
            MosfetFollowerCircuit {
                output_coupling: OutputCoupling::Capacitor,
                supply: audivane_protocol::circuit::FollowerSupply {
                    regulated: false,
                    mains_hz: Some(50.0),
                    ..MOSFET_FOLLOWER_REFERENCE.supply
                },
                ..MOSFET_FOLLOWER_REFERENCE
            },
        ),
        (
            "pp",
            MosfetFollowerCircuit {
                topology: FollowerTopology::PushPull,
                iq: 1.0,
                ..MOSFET_FOLLOWER_REFERENCE
            },
        ),
    ] {
        let a = Amp::new(&c, &load8(), 192_000.0).unwrap();
        let (vp, out) = (a.out[O_VP], a.out[O_SRC]);
        let v = Values::new(&c).unwrap();
        let gm = v.n.small_signal(c.iq, c.rail).0;
        let cgd = CGD.c0 * (1.0 + (c.rail - v.vgs_n) / CGD.v0).powf(-CGD.m);
        println!(
            "{name}: K_n {:.3} A/V^2 (g_m {gm:.3} S, V_gs {:.3} V); R_d {:.0} R_s {:.0}, \
             gate bias {:.2} V; Cgd {:.0} pF; +rail {vp:+.2} V, out DC {out:+.4} V, \
             servo {:+0.4} V, sink {:.3} A, e_src {:.2} V",
            v.n.k,
            v.vgs_n,
            v.r_d,
            v.r_sj,
            v.v_gate_bias,
            cgd * 1e12,
            a.servo,
            v.ccs_i,
            v.e_src,
        );
        assert!((out - 0.0).abs() < 0.05, "{name}: out DC {out}");
        assert!((vp - c.rail).abs() < 0.1, "{name}: +rail {vp}");
    }
}

/// The designed output impedance and threshold match the study's
/// devices.
#[test]
fn the_output_device_is_the_studys() {
    for (c, k, gm) in [
        (MOSFET_FOLLOWER_REFERENCE, 1.645, 3.699),
        (
            MosfetFollowerCircuit {
                topology: FollowerTopology::PushPull,
                iq: 1.0,
                ..MOSFET_FOLLOWER_REFERENCE
            },
            1.170,
            2.206,
        ),
    ] {
        let v = Values::new(&c).unwrap();
        println!("K_n {:.3} (study {k:.3}), V_gs {:.3}", v.n.k, v.vgs_n);
        assert!((v.n.k - k).abs() < 0.01, "{} vs {k}", v.n.k);
        assert!((v.n.small_signal(c.iq, c.rail).0 - gm).abs() < 0.01);
    }
    let v = Values::new(&MOSFET_FOLLOWER_REFERENCE).unwrap();
    assert!((v.vgs_n - 5.081).abs() < 0.01);
    assert!((v.v_gate_bias + 14.25).abs() < 0.05);
}

/// A mains-fed supply puts its ripple at the output (the study: 100 Hz
/// at -101 dBFS single-ended, 200 Hz lower) and reports its mains for
/// the hum table; an averaged-DC supply reports none.
#[test]
fn a_mains_supply_hums_at_its_ripple() {
    let mains = MosfetFollowerCircuit {
        supply: audivane_protocol::circuit::FollowerSupply {
            regulated: false,
            mains_hz: Some(50.0),
            ..MOSFET_FOLLOWER_REFERENCE.supply
        },
        ..MOSFET_FOLLOWER_REFERENCE
    };
    let rate = 192_000.0;
    let mut a = Amp::new(&mains, &load8(), rate).unwrap();
    assert_eq!(a.mains_hz(rate), Some(50.0));
    let n = rate as usize;
    let mut y = Vec::with_capacity(n);
    for _ in 0..n {
        let held = a.y;
        y.push(a.tick(0.0, 1, ITER, 3 * ITER).0.unwrap_or(held));
    }
    let mag = |f: f64| {
        let w = TAU * f / rate;
        let seg = &y[n / 2..];
        let (mut re, mut im) = (0.0, 0.0);
        for (i, &v) in seg.iter().enumerate() {
            let ph = w * (i + n / 2) as f64;
            re += v * ph.cos();
            im += v * ph.sin();
        }
        2.0 * re.hypot(im) / seg.len() as f64
    };
    // The sample out is normalised to 12.8 V peak at 0 dBFS.
    let h100 = 20.0 * (mag(100.0) * 12.8 / 12.8).log10();
    let h50 = 20.0 * mag(50.0).log10();
    println!("idle hum: 50 Hz {h50:.1} dBFS, 100 Hz {h100:.1} dBFS (study about -101)");
    assert!((-130.0..=-60.0).contains(&h100), "{h100}");
    assert!(h50 < h100 - 6.0, "{h50} vs {h100}");
    let averaged = MosfetFollowerCircuit {
        supply: audivane_protocol::circuit::FollowerSupply {
            mains_hz: None,
            ..mains.supply
        },
        ..mains
    };
    let b = Amp::new(&averaged, &load8(), rate).unwrap();
    assert_eq!(b.mains_hz(rate), None);
}

/// An operating point the stage cannot reach is refused, by name.
#[test]
fn an_impossible_operating_point_is_refused() {
    // A complementary pair's source resistors floor its output
    // impedance (2 x 0.1 ohm in parallel): 0.04 ohm cannot be reached.
    let mut c = MOSFET_FOLLOWER_REFERENCE;
    c.topology = FollowerTopology::PushPull;
    c.iq = 1.0;
    c.source_ohm = 0.04;
    let e = Values::new(&c).err().unwrap();
    println!("{e}");
    assert!(e.contains("model.source_ohm"), "{e}");
    // A single-ended stage whose gm would have to be negative (past the
    // sink's own conductance) is refused too.
    let mut c = MOSFET_FOLLOWER_REFERENCE;
    c.source_ohm = 300.0;
    assert!(Values::new(&c).is_err());
}

/// A +12 dBFS 1 kHz sine into 8 ohm clips the way the study's does:
/// the positive half at the rail (+19.8 V), the negative where the JFET
/// leaves saturation (-14.7 V, before the sink's -I_q R at -16 V).
#[test]
fn clipping_reaches_the_rails_and_the_jfet_leaves_saturation_first() {
    let rate = 192_000.0;
    let mut a = Amp::new(&MOSFET_FOLLOWER_REFERENCE, &load8(), rate).unwrap();
    let w = TAU * 1000.0 / rate;
    let (mut hi, mut lo) = (f64::MIN, f64::MAX);
    for i in 0..(0.4 * rate) as usize {
        let _ = a.tick(4.0 * (w * i as f64).cos(), 1, ITER, 3 * ITER);
        // The physical load voltage (the outputs are in volts; the
        // sample out is normalised).
        let v = a.out[O_OUT];
        hi = hi.max(v);
        lo = lo.min(v);
    }
    println!("+12 dBFS 1 kHz 8 ohm: load peaks {hi:+.2} / {lo:+.2} V (study +19.78 / -14.71)");
    assert!((19.4..=20.0).contains(&hi), "{hi}");
    assert!((-15.2..=-14.3).contains(&lo), "{lo}");
}

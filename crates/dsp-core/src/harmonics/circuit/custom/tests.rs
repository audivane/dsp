//! Contract tests: the generic evaluator against the stock line stage,
//! the builder's limits and the gate's structural and stability rejects.

use super::deck::{BuildError, Deck, DeckBuilder, OutputLevel};
use super::model::Model;
use super::parts::triode::TriodeModel;
use super::reference::{StockLine, archetype, tube_output_stage_catalog};
use super::{Lane, Reject, TerminalLoad, admit, fixtures};
use crate::Complex64;
use crate::harmonics::circuit::solver::dk::StepCtx;
use std::sync::Arc;

/// Complex amplitudes of harmonics 1..=5 of `w` (rad/sample) over `y`.
fn harmonics(y: &[f64], w: f64, t0: usize) -> [Complex64; 5] {
    std::array::from_fn(|n| {
        let k = (n + 1) as f64 * w;
        let s: Complex64 = y
            .iter()
            .enumerate()
            .map(|(t, &v)| v * Complex64::from_polar(1.0, -k * (t0 + t) as f64))
            .sum();
        2.0 * s / y.len() as f64
    })
}

/// The note's harmonic rule: H1 within 0.1 dB; H2 to H5 within 1 dB of
/// each other above -90 dBc, else a complex error at or under -90 dBc.
fn assert_close(what: &str, a: &[Complex64; 5], b: &[Complex64; 5]) {
    let db = |x: f64| 20.0 * x.log10();
    let gain = db(a[0].norm() / b[0].norm());
    assert!(gain.abs() <= 0.1, "{what}: H1 {gain:.4} dB");
    // Each harmonic's phase relative to H1's (n phi1), over |H1|.
    let norm = |h: &[Complex64; 5], n: usize| {
        h[n] * Complex64::from_polar(1.0, -((n + 1) as f64) * h[0].arg()) / h[0].norm()
    };
    for n in 1..5 {
        let (ra, rb) = (norm(a, n), norm(b, n));
        let floor = 10f64.powf(-90.0 / 20.0);
        if ra.norm() > floor && rb.norm() > floor {
            let d = db(ra.norm() / rb.norm());
            assert!(d.abs() <= 1.0, "{what}: H{} {d:.3} dB", n + 1);
            assert!(
                ra.re * rb.re + ra.im * rb.im > 0.0,
                "{what}: H{} sign",
                n + 1
            );
        } else {
            let e = db((ra - rb).norm());
            assert!(e <= -90.0, "{what}: H{} error {e:.1} dBc", n + 1);
        }
    }
}

/// Drive both with the same 1 kHz sine in volts; compare 20 cycles after
/// 40 ms.
fn compare(what: &str, lane: &mut Lane, stock: &mut StockLine, rate: f64, peak: f64) {
    let w = std::f64::consts::TAU * 1000.0 / rate;
    let skip = (0.04 * rate) as usize;
    let n = (0.02 * rate) as usize;
    let (mut a, mut b) = (Vec::new(), Vec::new());
    for t in 0..skip + n {
        let x = peak * (w * t as f64).sin();
        let tick = lane.tick(x);
        let y = stock.tick(x).expect("stock solves");
        let out = tick
            .out
            .unwrap_or_else(|| panic!("{what}: {tick:?} at {t}"));
        if t >= skip {
            a.push(out);
            b.push(y);
        }
    }
    let (ha, hb) = (harmonics(&a, w, skip), harmonics(&b, w, skip));
    println!(
        "{what} {peak} V: H1 {:.6} / {:.6} V, H2 {:.2} / {:.2} dBc, H3 {:.2} / {:.2} dBc",
        ha[0].norm(),
        hb[0].norm(),
        20.0 * (ha[1].norm() / ha[0].norm()).log10(),
        20.0 * (hb[1].norm() / hb[0].norm()).log10(),
        20.0 * (ha[2].norm() / ha[0].norm()).log10(),
        20.0 * (hb[2].norm() / hb[0].norm()).log10(),
    );
    assert_close(&format!("{what} {peak} V"), &ha, &hb);
    assert_eq!(lane.stats.failed + lane.stats.skipped, 0, "{what}");
}

#[test]
fn tube_output_stage_matches_the_stock_line_stage_at_47k_and_100k() {
    let rate = 176_400.0;
    for ohm in [47e3, 100e3] {
        let load = archetype("headphone_dynamic_300").unwrap();
        let stock = StockLine::new(&tube_output_stage_catalog(ohm), &load, rate).unwrap();
        let deck = fixtures::tube_output_stage().unwrap();
        let admitted = admit(&deck, &TerminalLoad::Resistor(ohm), rate).unwrap();
        let mut lane = admitted.lane();
        for peak in [0.1, 2.0, 6.0] {
            lane.reset();
            let mut s = stock.clone();
            compare(&format!("line {ohm}"), &mut lane, &mut s, rate, peak);
        }
    }
}

#[derive(Debug)]
struct Wide;

impl Model for Wide {
    fn letter(&self) -> char {
        'x'
    }
    fn name(&self) -> &'static str {
        "wide"
    }
    fn terminals(&self) -> &'static [&'static str] {
        &["a", "b", "c", "d", "e"]
    }
    fn ports(&self) -> &'static [(usize, usize)] {
        &[(0, 4), (1, 4), (2, 4), (3, 4)]
    }
    fn couplings(&self) -> &'static [(usize, usize)] {
        &[(0, 1), (1, 0), (2, 3), (3, 2), (0, 2), (2, 0)]
    }
    fn eval(&self, _: StepCtx, _: &[f64], _: &[f64], _: &mut [f64], _: &mut [f64], _: &mut [f64]) {}
}

#[test]
fn the_builder_enforces_values_names_and_size_limits() {
    let mut d = DeckBuilder::new();
    assert!(matches!(
        d.resistor("r1", "a", "0", 0.01),
        Err(BuildError::OutOfRange { .. })
    ));
    assert!(matches!(
        d.capacitor("r2", "a", "0", 1e-6),
        Err(BuildError::WrongLetter { letter: 'c', .. })
    ));
    assert!(matches!(
        d.resistor("R1", "a", "0", 1.0),
        Err(BuildError::BadName { .. })
    ));
    d.resistor("r1", "a", "0", 1.0).unwrap();
    assert!(matches!(
        d.resistor("r1", "a", "0", 1.0),
        Err(BuildError::DuplicateId { .. })
    ));
    assert!(matches!(
        d.resistor("r2", "a", "a", 1.0),
        Err(BuildError::Shorted { .. })
    ));

    let mut d = DeckBuilder::new();
    for j in 0..24 {
        d.resistor(&format!("r{j}"), &format!("n{j}"), "0", 1e3)
            .unwrap();
    }
    assert_eq!(
        d.resistor("r24", "n24", "0", 1e3),
        Err(BuildError::TooManyNodes { max: 24 })
    );
    assert_eq!(d.nodes(), 24);

    let mut d = DeckBuilder::new();
    for j in 0..4 {
        d.triode(
            &format!("t{j}"),
            "p",
            &format!("g{j}"),
            "0",
            TriodeModel::MediumMu,
        )
        .unwrap();
    }
    assert_eq!(
        d.diode("d1", "a", "0", super::DiodeLaw::Silicon),
        Err(BuildError::TooManyPorts { max: 8 })
    );

    let mut d = DeckBuilder::new();
    d.device("x1", &["a", "b", "c", "d", "0"], Arc::new(Wide))
        .unwrap();
    assert_eq!(
        d.device("x2", &["e", "f", "g", "h", "0"], Arc::new(Wide)),
        Err(BuildError::TooManyCouplings { max: 10 })
    );
    assert_eq!(
        d.device("x3", &["a", "0"], Arc::new(Wide)),
        Err(BuildError::Terminals {
            id: "x3".into(),
            want: 5,
            got: 2
        })
    );

    let mut d = DeckBuilder::new();
    for j in 0..8 {
        d.capacitor(&format!("c{j}"), "a", "0", 1e-6).unwrap();
    }
    assert_eq!(
        d.inductor("l1", "a", "0", 1.0),
        Err(BuildError::TooManyReactives { max: 8 })
    );

    let mut d = DeckBuilder::new();
    for j in 0..6 {
        d.voltage(&format!("v{j}"), &format!("n{j}"), "0", 1.0)
            .unwrap();
    }
    assert_eq!(
        d.current("i1", "a", "0", 1e-3),
        Err(BuildError::TooManySources { max: 8 })
    );
    // Overflow is rejected before the nodes are created.
    assert_eq!(d.nodes(), 6);

    let mut d = DeckBuilder::new();
    for j in 0..64 {
        d.resistor(&format!("r{j}"), "a", "0", 1e3).unwrap();
    }
    assert_eq!(
        d.resistor("r64", "a", "0", 1e3),
        Err(BuildError::TooManyParts { max: 64 })
    );

    assert_eq!(
        DeckBuilder::new().finish().err(),
        Some(BuildError::Missing { what: ".in" })
    );
    let mut d = DeckBuilder::new();
    d.set_input("in", 100e3, 1.0).unwrap();
    d.set_output("out", OutputLevel::Line, 1.0).unwrap();
    d.resistor("r1", "in", "out", 1e3).unwrap();
    assert_eq!(
        d.finish().err(),
        Some(BuildError::Missing {
            what: "nonlinear part"
        })
    );
}

/// A medium-mu stage around `grid`, its plate coupled to the output.
fn stage(d: &mut DeckBuilder, j: usize, grid: &str) -> String {
    let p = format!("p{j}");
    d.resistor(&format!("rp{j}"), "b", &p, 22e3).unwrap();
    d.resistor(&format!("rk{j}"), &format!("k{j}"), "0", 1.5e3)
        .unwrap();
    d.triode(
        &format!("t{j}"),
        &p,
        grid,
        &format!("k{j}"),
        TriodeModel::MediumMu,
    )
    .unwrap();
    p
}

fn base() -> DeckBuilder {
    let mut d = DeckBuilder::new();
    d.set_input("in", 100e3, 0.5).unwrap();
    d.set_output("out", OutputLevel::Line, 2.0).unwrap();
    d.voltage("vb", "b", "0", 250.0).unwrap();
    d
}

/// Two stages cross-coupled through capacitors: an astable multivibrator
/// whose DC point is a growing mode.
#[test]
fn the_gate_rejects_an_unstable_deck() {
    let mut d = base();
    d.resistor("r1", "in", "g0", 1e6).unwrap();
    let p0 = stage(&mut d, 0, "g0");
    let p1 = stage(&mut d, 1, "g1");
    d.capacitor("c01", &p0, "g1", 10e-9).unwrap();
    d.resistor("rg1", "g1", "0", 1e6).unwrap();
    d.capacitor("c10", &p1, "g0", 10e-9).unwrap();
    d.capacitor("c2", &p1, "out", 1e-6).unwrap();
    let r = admit(&d.finish().unwrap(), &TerminalLoad::Resistor(100e3), 192e3);
    assert!(
        matches!(r, Err(Reject::Unstable { rate, radius }) if rate == 192e3 && radius > 1.0),
        "{:?}",
        r.err()
    );
}

/// A plate load split into a 1 k element to an internal node and a 21 k
/// winding port from there to the rail: a part with an internal node
/// whose only DC return is a port. `dc` declares that path; `cap` adds a
/// 1 nF element across the winding.
#[derive(Debug)]
struct Wound {
    dc: bool,
    cap: bool,
}

impl Model for Wound {
    fn letter(&self) -> char {
        'x'
    }
    fn name(&self) -> &'static str {
        "wound"
    }
    fn terminals(&self) -> &'static [&'static str] {
        &["plate", "rail"]
    }
    fn internal_nodes(&self) -> &'static [&'static str] {
        &["m"]
    }
    fn ports(&self) -> &'static [(usize, usize)] {
        &[(1, 2)]
    }
    fn elements(&self) -> Vec<crate::harmonics::circuit::solver::dk::Elem> {
        use crate::harmonics::circuit::solver::dk::Elem;
        let mut e = vec![Elem::R(0, 2, 1e3)];
        if self.cap {
            e.push(Elem::C(1, 2, 1e-9));
        }
        e
    }
    fn dc_paths(&self) -> &'static [(usize, usize)] {
        if self.dc { &[(1, 2)] } else { &[] }
    }
    fn eval(&self, _: StepCtx, v: &[f64], _: &[f64], i: &mut [f64], jd: &mut [f64], _: &mut [f64]) {
        i[0] = v[0] / 21e3;
        jd[0] = 1.0 / 21e3;
    }
}

/// A medium-mu stage whose plate load is [`Wound`].
fn wound_stage(dc: bool) -> Deck {
    let mut d = base();
    d.resistor("r1", "in", "g", 1e3).unwrap();
    d.resistor("rk", "k", "0", 1.5e3).unwrap();
    d.triode("t1", "p", "g", "k", TriodeModel::MediumMu)
        .unwrap();
    d.device("x1", &["p", "b"], Arc::new(Wound { dc, cap: false }))
        .unwrap();
    d.capacitor("c1", "p", "out", 1e-6).unwrap();
    d.finish().unwrap()
}

#[test]
fn a_part_with_an_internal_node_and_no_dc_path_floats() {
    let r = admit(&wound_stage(false), &TerminalLoad::Resistor(100e3), 192e3);
    assert_eq!(r.err(), Some(Reject::FloatingDc { node: "p".into() }));
}

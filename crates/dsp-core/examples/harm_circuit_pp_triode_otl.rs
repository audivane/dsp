//! Push-pull triode and line/OTL reference circuits against their layer systems.
//!
//! cargo run -p audivane-dsp-core --example harm_circuit_pp_triode_otl --
//! [response spectra clip burst imd otl decompose feedback variants cost robust] (default: all).
//! `FB_LIST="14 20"` limits the feedback amounts; `ROBUST_ONLY=<text>` the
//! push-pull combinations whose name contains it.

#[path = "harm_circuit_pp_triode_otl/circuit.rs"]
mod circuit;
// The study's solver, which its Koren module below is written against.
#[path = "harm_circuit_study/dk.rs"]
#[allow(dead_code, reason = "Only the study's Koren module uses it")]
mod dk;
#[path = "harm_circuit_pp_triode_otl/line.rs"]
mod line;
#[path = "harm_circuit_pp_triode_otl/loads.rs"]
mod loads;
#[path = "harm_circuit_pp_triode_otl/push_pull.rs"]
mod push_pull;
#[path = "harm_circuit_pp_triode_otl/dk.rs"]
mod solver;
#[path = "harm_circuit_study/set_amp.rs"]
#[allow(
    dead_code,
    reason = "Reuse the study's Koren implementation and parameters"
)]
mod triode_law;

#[path = "../tests/common/harmonics_reference.rs"]
mod reference;

use audivane_dsp_core::{Stage, harmonics::Harmonics};
use audivane_protocol::{ImpedanceCurve, ImpedancePoint, LoadRef};
use line::LineStage;
use push_pull::PushPull;
use reference::fitted_system;
use std::f64::consts::TAU;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

const RATE: f64 = 192_000.0;
const FS: usize = 192_000;

#[derive(Clone)]
enum Model {
    Pp(Box<PushPull>),
    Line(Box<LineStage>),
}

impl Model {
    fn tick(&mut self, x: f64) -> f64 {
        match self {
            Self::Pp(m) => m.tick(x),
            Self::Line(m) => m.tick(x),
        }
    }

    fn reset(&mut self) {
        match self {
            Self::Pp(m) => m.reset(),
            Self::Line(m) => m.reset(),
        }
    }

    /// Idle restores, substepped samples, kept unconverged samples, and
    /// the most Newton iterations of a full-step solve.
    fn stats(&self) -> (u64, u64, u64, usize) {
        let (h, it) = match self {
            Self::Pp(m) => (m.health(), m.max_iterations()),
            Self::Line(m) => (m.health(), m.max_iterations()),
        };
        (h.resets, h.substepped, h.kept, it)
    }

    fn run(&mut self, x: &[f64]) -> Vec<f64> {
        x.iter().map(|&s| self.tick(s)).collect()
    }
}

#[derive(Clone, Copy)]
struct Case {
    id: &'static str,
    /// Load override for the layer system. The line circuits have no
    /// shipped output-stage network and use 47k / 100k next-stage inputs.
    resistor: Option<f64>,
}

fn cases() -> impl Iterator<Item = Case> {
    [
        ("pp_triode_amp", 8.0),
        ("pp_triode_amp_mismatched", 8.0),
        ("tube_output_stage", 47_000.0),
        ("tube_pre_ss_power", 47_000.0),
        ("tube_otl_headphone", 300.0),
    ]
    .into_iter()
    .flat_map(|(id, r)| [None, Some(r)].map(|resistor| Case { id, resistor }))
}

impl Case {
    fn name(self) -> String {
        let load = self
            .resistor
            .map_or("default".into(), |r| format!("{r:.0} ohm"));
        format!("{} {load}", self.id)
    }

    fn circuit(self) -> Model {
        match self.id {
            "pp_triode_amp" | "pp_triode_amp_mismatched" => {
                let load = match self.resistor {
                    Some(_) => push_pull::Load::Resistor,
                    None => push_pull::Load::Speaker,
                };
                let mut p = push_pull::Params::class_a(load);
                if self.id.ends_with("_mismatched") {
                    p.mismatch_db = 1.0;
                }
                Model::Pp(Box::new(PushPull::new(p, RATE).expect("PP circuit")))
            }
            "tube_otl_headphone" => {
                let load = self
                    .resistor
                    .map_or(line::Load::Headphone, line::Load::Resistor);
                let p = line::Params::otl(load, 7.5);
                Model::Line(Box::new(LineStage::new(p, RATE).expect("OTL circuit")))
            }
            "tube_output_stage" | "tube_pre_ss_power" => {
                let rms = if self.id == "tube_output_stage" {
                    2.0
                } else {
                    2.1
                };
                let p = line::Params::line(self.resistor.unwrap_or(100e3), rms);
                Model::Line(Box::new(LineStage::new(p, RATE).expect("line circuit")))
            }
            _ => unreachable!(),
        }
    }

    fn layer(self) -> Harmonics {
        let mut cfg = fitted_system(self.id);
        if let (Some(ohm), Some(out)) = (self.resistor, cfg.output_stage.as_mut()) {
            out.load = Some(LoadRef::Curve(ImpedanceCurve {
                name: format!("{ohm:.0} ohm"),
                points: [5.0, 1000.0, 100_000.0]
                    .map(|hz| ImpedancePoint {
                        hz,
                        ohm,
                        deg: Some(0.0),
                    })
                    .to_vec(),
            }));
        }
        Harmonics::try_analysis(&cfg, RATE, 1).expect("layer model")
    }
}

fn layer_run(layer: &mut Harmonics, x: &[f64]) -> Vec<f64> {
    layer.reset();
    let mut y = x.to_vec();
    for chunk in y.chunks_mut(512) {
        layer.process(&mut [chunk]);
    }
    y
}

fn db(x: f64) -> f64 {
    20.0 * x.abs().max(1e-12).log10()
}

fn amp(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

fn signal(seconds: f64, mut sample: impl FnMut(f64) -> f64) -> Vec<f64> {
    (0..(seconds * RATE).round() as usize)
        .map(|i| sample(i as f64 / RATE))
        .collect()
}

fn fade(t: f64) -> f64 {
    0.5 - 0.5 * (TAU * 0.5 * (t / 0.02).min(1.0)).cos()
}

fn tone(hz: f64, dbfs: f64) -> Vec<f64> {
    // The power-grid leaks and OTL coupling caps can settle slowly.
    let seconds = if hz <= 100.0 { 1.0 } else { 0.5 };
    signal(seconds, |t| amp(dbfs) * fade(t) * (TAU * hz * t).cos())
}

fn bin(y: &[f64], hz: f64) -> f64 {
    let w = TAU * hz / RATE;
    let (ds, dc) = w.sin_cos();
    let (mut s, mut c, mut re, mut im) = (0.0, 1.0, 0.0, 0.0);
    for (i, &x) in y.iter().enumerate() {
        if i % 4096 == 0 {
            (s, c) = (w * i as f64).sin_cos();
        }
        re += x * c;
        im += x * s;
        (s, c) = (s * dc + c * ds, c * dc - s * ds);
    }
    2.0 * re.hypot(im) / y.len() as f64
}

fn steady(x: &[f64]) -> &[f64] {
    &x[x.len() - FS / 5..]
}

fn harmonics(y: &[f64], hz: f64) -> [f64; 9] {
    // Each carrier and harmonic is on a DFT bin and separated by at least
    // four bins. A periodic Hann window rejects settling leakage from DC.
    let y = steady(y);
    let w = TAU / y.len() as f64;
    let windowed: Vec<_> = y
        .iter()
        .enumerate()
        .map(|(i, &s)| s * (1.0 - (w * i as f64).cos()))
        .collect();
    std::array::from_fn(|k| bin(&windowed, hz * (k + 1) as f64))
}

fn format_h(h: [f64; 9]) -> String {
    h[1..]
        .iter()
        .map(|v| format!("{:6.1}", db(v / h[0])))
        .collect::<Vec<_>>()
        .join(" ")
}

fn peak(x: &[f64]) -> f64 {
    x.iter().fold(0.0_f64, |max, x| max.max(x.abs()))
}

/// Run independent cases on a pool sized from available CPUs. Each case
/// has its own warmed operating point and can reset between tone probes.
fn parallel_rows(cases: &[Case], run: impl Fn(Case) -> String + Sync) {
    parallel_map(cases, |&case| run(case));
}

/// Run independent jobs on a pool sized from available CPUs and print
/// their rows in order.
fn parallel_map<T: Sync>(items: &[T], run: impl Fn(&T) -> String + Sync) {
    let next = AtomicUsize::new(0);
    let run = &run;
    let next = &next;
    let rows: Vec<_> = (0..items.len())
        .map(|_| std::sync::OnceLock::new())
        .collect();
    let rows = &rows;
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get());
    std::thread::scope(|scope| {
        for _ in 0..workers.min(items.len()) {
            scope.spawn(move || {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(i) else { break };
                    rows[i].set(run(item)).unwrap();
                }
            });
        }
    });
    for row in rows {
        print!("{}", row.get().unwrap());
    }
}

fn response(case: Case) -> String {
    use std::fmt::Write;
    let mut m = case.circuit();
    let mut layer = case.layer();
    let x = tone(1000.0, -60.0);
    let cr = bin(steady(&m.run(&x)), 1000.0);
    let lr = bin(steady(&layer_run(&mut layer, &x)), 1000.0);
    let mut out = format!(
        "{} small-signal gain relative to its own 1 kHz (circuit/layer)",
        case.name()
    );
    for hz in [10.0, 20.0, 40.0, 95.0, 1000.0, 2400.0, 10_000.0, 20_000.0] {
        m.reset();
        let x = tone(hz, -60.0);
        let c = db(bin(steady(&m.run(&x)), hz) / cr);
        let l = db(bin(steady(&layer_run(&mut layer, &x)), hz) / lr);
        write!(out, " {hz:.0}:{c:+.3}/{l:+.3}").unwrap();
    }
    writeln!(out).unwrap();
    out
}

fn spectra(case: Case) -> String {
    use std::fmt::Write;
    let mut model = case.circuit();
    let mut layer = case.layer();
    let mut out = format!(
        "{}: H2 H3 H4 H5 H6 H7 H8 H9 (dBc)
",
        case.name()
    );
    let levels = [-30.0, -24.0, -18.0, -12.0, -6.0, -3.0, 0.0].map(|level| (1000.0, level));
    let freqs = [20.0, 40.0, 95.0, 200.0, 2400.0, 5000.0, 10_000.0].map(|hz| (hz, 0.0));
    for (hz, level) in levels.into_iter().chain(freqs) {
        model.reset();
        let x = tone(hz, level);
        let before = model.stats().0;
        let c = harmonics(&model.run(&x), hz);
        assert_eq!(
            model.stats().0,
            before,
            "{} {hz} Hz at {level} dBFS",
            case.name()
        );
        let l = harmonics(&layer_run(&mut layer, &x), hz);
        writeln!(
            out,
            "{hz:5.0} {level:4.0} C {} | L {}",
            format_h(c),
            format_h(l)
        )
        .unwrap();
    }
    out
}

fn clip(case: Case) -> String {
    use std::fmt::Write;
    let mut model = case.circuit();
    let mut layer = case.layer();
    let mut out = format!(
        "{}: compression dB / peak dBFS / crest dB / H2, H3 dBc
",
        case.name()
    );
    let x = tone(1000.0, -40.0);
    let cg = bin(steady(&model.run(&x)), 1000.0) / 0.01;
    let lg = bin(steady(&layer_run(&mut layer, &x)), 1000.0) / 0.01;
    for level in [0.0, 3.0, 6.0, 9.0, 12.0] {
        model.reset();
        let x = tone(1000.0, level);
        let c = model.run(&x);
        let l = layer_run(&mut layer, &x);
        write!(out, "{level:+3.0}").unwrap();
        for (label, y, g) in [("C", c, cg), ("L", l, lg)] {
            let y = steady(&y);
            let h = harmonics(y, 1000.0);
            let pk = peak(y);
            let rms = (y.iter().map(|s| s * s).sum::<f64>() / y.len() as f64).sqrt();
            write!(
                out,
                " {label} {:+.2} {:+.2} {:.2} {:.1} {:.1}",
                db(h[0] / (g * amp(level))),
                db(pk),
                db(pk / rms),
                db(h[1] / h[0]),
                db(h[2] / h[0])
            )
            .unwrap();
        }
        writeln!(out).unwrap();
    }
    out
}

fn burst(case: Case) -> String {
    burst_with(case, &case.name(), case.circuit())
}

fn burst_with(case: Case, name: &str, mut model: Model) -> String {
    use std::fmt::Write;
    let x = signal(0.8, |t| {
        let high = (0.1..0.4).contains(&t);
        amp(if high { 12.0 } else { -20.0 }) * fade(t) * (TAU * 1000.0 * t).sin()
    });
    let mut before = [0.0, 0.0];
    let mut during = before;
    let mut y = Vec::with_capacity(x.len());
    let interval = FS / 100; // ten whole periods at 1 kHz
    for (i, &s) in x.iter().enumerate() {
        y.push(model.tick(s));
        let end = if i < FS / 10 { FS / 10 } else { 2 * FS / 5 };
        if (end - interval..end).contains(&i) {
            let state = match &model {
                Model::Pp(m) => [
                    m.observe()[push_pull::GRID_L],
                    m.observe()[push_pull::BPLUS],
                ],
                Model::Line(m) if case.id == "tube_otl_headphone" => [
                    m.observe()[line::GRID_TO_CATHODE],
                    m.observe()[line::CATHODE],
                ],
                Model::Line(m) => [
                    m.observe()[line::DRIVER_GRID_TO_CATHODE],
                    m.observe()[line::CATHODE],
                ],
            };
            let mean = if i < FS / 10 {
                &mut before
            } else {
                &mut during
            };
            for (value, sample) in mean.iter_mut().zip(state) {
                *value += sample / interval as f64;
            }
        }
    }
    let layer = layer_run(&mut case.layer(), &x);
    let mut out = format!("{name} burst: C/L gain at 10, 30, 60, 100, 200, 300 ms after release");
    for ms in [10, 30, 60, 100, 200, 300] {
        let a = 2 * FS / 5 + ms * FS / 1000;
        let b = a + FS / 100;
        for y in [&y, &layer] {
            let baseline = bin(&y[8 * FS / 100..9 * FS / 100], 1000.0);
            write!(out, " {:+.2}", db(bin(&y[a..b], 1000.0) / baseline)).unwrap();
        }
    }
    writeln!(
        out,
        " grid-cathode {:.2}->{:.2} V, B+ (PP) or cathode {:.2}->{:.2} V",
        before[0], during[0], before[1], during[1]
    )
    .unwrap();
    out
}

fn imd(case: Case) -> String {
    use std::fmt::Write;
    let mut model = case.circuit();
    let mut out = case.name();
    for (name, f1, f2, a1, offsets) in [
        ("SMPTE", 60.0, 7000.0, 0.8, [6940.0, 7060.0, 6880.0, 7120.0]),
        (
            "CCIF",
            19_000.0,
            20_000.0,
            0.5,
            [1000.0, 39_000.0, 18_000.0, 21_000.0],
        ),
    ] {
        for level in [-12.0, 0.0, 12.0] {
            model.reset();
            let x = signal(0.5, |t| {
                amp(level)
                    * fade(t)
                    * (a1 * (TAU * f1 * t).cos() + (1.0 - a1) * (TAU * f2 * t).cos())
            });
            let c = model.run(&x);
            let l = layer_run(&mut case.layer(), &x);
            write!(out, " {name}@{level:+.0}").unwrap();
            for y in [&c, &l] {
                let y = steady(y);
                let ref_amp = bin(y, f2);
                for hz in offsets {
                    write!(out, " {:.1}", db(bin(y, hz) / ref_amp)).unwrap();
                }
                out.push_str(" /");
            }
        }
    }
    out.push('\n');
    out
}

fn otl_loads() {
    println!(
        "OTL at 1 kHz: resistance, grid Vpk, physical tap Vpk, H2/H3 dBc (circuit/load-law study H2)"
    );
    for (r, study) in [
        (600.0, -54.3),
        (300.0, -48.2),
        (100.0, -32.7),
        (32.0, -26.5),
    ] {
        let case = Case {
            id: "tube_otl_headphone",
            resistor: Some(r),
        };
        let Model::Line(mut m) = case.circuit() else {
            unreachable!()
        };
        for level in [0.0, 12.0] {
            m.reset();
            let x = tone(1000.0, level);
            let (y, grid): (Vec<_>, Vec<_>) = x
                .iter()
                .map(|&s| {
                    let y = m.tick(s);
                    (y, m.observe()[line::GRID])
                })
                .unzip();
            let h = harmonics(&y, 1000.0);
            let gv = bin(steady(&grid), 1000.0);
            let grid_h2 = db(bin(steady(&grid), 2000.0) / gv);
            let layer = harmonics(&layer_run(&mut case.layer(), &x), 1000.0);
            println!(
                "{r:3.0} {level:+.0} dBFS: grid {gv:.2} (H2 {grid_h2:.2}) tap {:.2} H2 {:.2} H3 {:.2}, base layer H2 {:.2}, study H2 {study:.1}",
                h[0] / m.out_units.abs(),
                db(h[1] / h[0]),
                db(h[2] / h[0]),
                db(layer[1] / layer[0])
            );
        }
    }
    // Production spread with the resistors fixed: the H2 near 300 ohm is
    // the difference of the driver's and the follower's.
    let jobs: Vec<(&str, (f64, f64))> = vec![
        ("nominal", (1.0, 1.0)),
        ("driver x0.8", (0.8, 1.0)),
        ("driver x1.25", (1.25, 1.0)),
        ("follower x0.8", (1.0, 0.8)),
        ("follower x1.25", (1.0, 1.25)),
    ];
    println!("OTL tube spread (current-law strength), H2 dBc at 600/300/100/32 ohm, 0 dBFS:");
    parallel_map(&jobs, |&(name, spread)| {
        let mut row = format!("  {name:15}");
        for r in [600.0, 300.0, 100.0, 32.0] {
            let mut p = line::Params::otl(line::Load::Resistor(r), 7.5);
            p.spread = spread;
            let mut m = Model::Line(Box::new(LineStage::new(p, RATE).expect("OTL")));
            let h = harmonics(&m.run(&tone(1000.0, 0.0)), 1000.0);
            row += &format!(" {:6.1}", db(h[1] / h[0]));
        }
        row + "\n"
    });
}

fn pp(p: push_pull::Params) -> PushPull {
    PushPull::new(p, RATE).expect("PP circuit")
}

/// H2 and H3 at 1 kHz.
fn pp_h(m: &mut PushPull, dbfs: f64) -> (f64, f64) {
    m.reset();
    let y: Vec<_> = tone(1000.0, dbfs).into_iter().map(|x| m.tick(x)).collect();
    let h = harmonics(&y, 1000.0);
    (db(h[1] / h[0]), db(h[2] / h[0]))
}

/// Where the matched amp's H2 and H3 come from: the full circuit, the
/// power pair alone (front tubes linear), the front alone (power tubes
/// linear), for each splitter.
fn decompose() {
    use push_pull::{Linear, Load, Params, Splitter, Tail};
    let a = Params::class_a(Load::Resistor);
    let mut jobs = Vec::new();
    for (name, splitter, input_stage) in [
        (
            "LTP resistor tail + input stage",
            Splitter::LongTailedPair(push_pull::RESISTOR_TAIL),
            true,
        ),
        (
            "LTP current-source tail + input stage",
            Splitter::LongTailedPair(Tail::CurrentSource),
            true,
        ),
        (
            "LTP resistor tail, no input stage",
            Splitter::LongTailedPair(push_pull::RESISTOR_TAIL),
            false,
        ),
        ("ideal split, two CC drivers", Splitter::IdealSplit, false),
    ] {
        for (part, linear) in [
            ("full", Linear::default()),
            (
                "power pair",
                Linear {
                    front: true,
                    power: false,
                },
            ),
            (
                "front",
                Linear {
                    front: false,
                    power: true,
                },
            ),
        ] {
            jobs.push((
                format!("{name}, {part}"),
                Params {
                    splitter,
                    input_stage,
                    linear,
                    ..a
                },
            ));
        }
    }
    for trim in [1.0, 1.06, 1.16] {
        jobs.push((
            format!("LTP resistor tail, trim {trim}"),
            Params {
                splitter: Splitter::LongTailedPair(Tail::Resistor { trim }),
                ..a
            },
        ));
    }
    jobs.push((
        "LTP current-source tail, 3 % imbalance".into(),
        Params {
            splitter: Splitter::LongTailedPair(Tail::CurrentSource),
            split_trim: 1.03,
            ..a
        },
    ));
    jobs.push((
        "LTP resistor tail, 1 dB mismatch".into(),
        Params {
            mismatch_db: 1.0,
            ..a
        },
    ));
    jobs.push((
        "LTP resistor tail, 1 dB mismatch, linear core".into(),
        Params {
            mismatch_db: 1.0,
            linear_core: true,
            ..a
        },
    ));
    println!("Class A 8 ohm, 1 kHz: H2/H3 dBc at -12 and 0 dBFS");
    parallel_map(&jobs, |(name, p)| {
        let mut m = pp(*p);
        let (h2, h3) = pp_h(&mut m, -12.0);
        let (g2, g3) = pp_h(&mut m, 0.0);
        format!("  {name:52} {h2:6.1}/{h3:6.1}  {g2:6.1}/{g3:6.1}\n")
    });
}

/// Small-signal response and stability for each feedback amount.
fn feedback() {
    use push_pull::{Load, Params};
    let freqs = [
        2.0, 5.0, 10.0, 20.0, 5e3, 10e3, 20e3, 30e3, 40e3, 50e3, 70e3, 100e3,
    ];
    let mut jobs = Vec::new();
    let list = std::env::var("FB_LIST").unwrap_or("0 6 10 14 20 26".into());
    for fb in list.split(' ').filter_map(|x| x.parse::<f64>().ok()) {
        for load in [Load::Resistor, Load::Speaker] {
            jobs.push((fb, load));
        }
    }
    println!("Feedback: dB at {freqs:?} Hz relative to 1 kHz; peak; overload resets");
    parallel_map(&jobs, |&(fb, load)| {
        let mut m = pp(Params::class_a(load).with_feedback(fb));
        let mut row = format!(
            "  {fb:4.1} dB {load:?} (R {:.0} ohm):",
            m.feedback_ohm.min(1e12)
        );
        let (mut peak, mut at) = (f64::NEG_INFINITY, 0.0);
        for hz in freqs {
            let g = m.response_db(RATE, hz);
            if g > peak {
                (peak, at) = (g, hz);
            }
            row += &format!(" {g:+.2}");
        }
        // Fine sweep of the treble for the peak.
        let mut hz = 20e3;
        while hz < 200e3 {
            let g = m.response_db(RATE, hz);
            if g > peak {
                (peak, at) = (g, hz);
            }
            hz *= 1.12;
        }
        let (h2, h3) = pp_h(&mut m, 0.0);
        m.reset();
        let before = m.health();
        let mut big: f64 = 0.0;
        for i in 0..FS / 2 {
            let t = i as f64 / RATE;
            let y = m.tick(4.0 * (TAU * 100.0 * t).sin().signum());
            big = big.max(y.abs());
        }
        let after = m.health();
        row += &format!(
            " | peak {peak:+.2} dB at {:.3} kHz, H2/H3 {h2:.1}/{h3:.1} | +12 dBFS 100 Hz square: peak {:.2}, {} substepped, {} kept, {} resets\n",
            at / 1e3,
            big,
            after.substepped - before.substepped,
            after.kept - before.kept,
            after.resets - before.resets
        );
        row
    });
}

fn variants() {
    use push_pull::{Bias, Drive, Load, Params, Supply};
    let a = Params::class_a(Load::Resistor);
    let b = Params::class_ab1(Load::Resistor);
    let jobs = [
        ("A fixed regulated", a),
        ("AB1 fixed regulated", b),
        (
            "AB1 fixed silicon",
            Params {
                supply: Supply::SiliconRectified,
                ..b
            },
        ),
        (
            "AB1 fixed tube",
            Params {
                supply: Supply::TubeRectified,
                ..b
            },
        ),
        (
            "A cathode bypassed, tube",
            Params {
                bias: Bias::Cathode {
                    bypass_f: Some(470e-6),
                },
                supply: Supply::TubeRectified,
                ..a
            },
        ),
        (
            "A cathode unbypassed",
            Params {
                bias: Bias::Cathode { bypass_f: None },
                ..a
            },
        ),
        (
            "A fixed, cathode follower drive",
            Params {
                drive: Drive::CathodeFollower,
                ..a
            },
        ),
        (
            "AB1 fixed, cathode follower drive",
            Params {
                drive: Drive::CathodeFollower,
                ..b
            },
        ),
        ("A fixed, 14 dB feedback", a.with_feedback(14.0)),
        (
            "A fixed mismatch 1 dB",
            Params {
                mismatch_db: 1.0,
                ..a
            },
        ),
    ];
    parallel_map(&jobs, |&(name, params)| {
        let mut m = pp(params);
        let idle = m.idle();
        let mut out = format!(
            "{name}: {:.2}/{:.2} mA, Vgk {:.2}/{:.2} V, ratio {:.2}:1, DC flux {:.4} Wb-turn per half, B+ {:.2} V\n",
            1e3 * idle[push_pull::DROP_L] / push_pull::WINDING_OHM,
            1e3 * idle[push_pull::DROP_R] / push_pull::WINDING_OHM,
            idle[push_pull::GRID_L],
            idle[push_pull::GRID_R],
            m.ratio,
            m.core_flux(),
            idle[push_pull::BPLUS],
        );
        for level in [0.0, 6.0, 12.0] {
            m.reset();
            let (mut b_min, mut b_max) = (f64::INFINITY, f64::NEG_INFINITY);
            let (mut g_min, mut g_max) = (f64::INFINITY, f64::NEG_INFINITY);
            let y: Vec<_> = tone(1000.0, level)
                .into_iter()
                .map(|x| {
                    let y = m.tick(x);
                    let o = m.observe();
                    b_min = b_min.min(o[push_pull::BPLUS]);
                    b_max = b_max.max(o[push_pull::BPLUS]);
                    g_min = g_min.min(o[push_pull::GRID_L]);
                    g_max = g_max.max(o[push_pull::GRID_L]);
                    y
                })
                .collect();
            let h = harmonics(&y, 1000.0);
            let physical = h[0] / m.out_units;
            out += &format!(
                "  {level:+.0} dBFS: H2/H3 {:.1}/{:.1}, {:.2} W into 8 ohm, compression {:.2} dB, B+ {b_min:.1}..{b_max:.1} V, grid-cathode {g_min:.1}..{g_max:.1} V, {} substepped\n",
                db(h[1] / h[0]),
                db(h[2] / h[0]),
                physical * physical / 16.0,
                db(h[0] / amp(level)),
                m.health().substepped
            );
        }
        out
    });

    // The core at the flux layer's anchor (+4 dBFS, 22 Hz): the core
    // alone (linear tubes), the full circuit, and with a linear core.
    let jobs = [
        (
            "linear tubes",
            Params {
                linear: push_pull::Linear {
                    front: true,
                    power: true,
                },
                ..a
            },
        ),
        ("full", a),
        (
            "linear core",
            Params {
                linear_core: true,
                ..a
            },
        ),
        (
            "speaker, full",
            Params {
                load: Load::Speaker,
                ..a
            },
        ),
        (
            "speaker, linear core",
            Params {
                load: Load::Speaker,
                linear_core: true,
                ..a
            },
        ),
    ];
    println!("22 Hz +4 dBFS, 8 ohm unless stated: H3 dBc, peak flux / saturation");
    parallel_map(&jobs, |&(name, params)| {
        let mut m = pp(params);
        let mut flux: f64 = 0.0;
        let y: Vec<_> = signal(1.0, |t| amp(4.0) * fade(t) * (TAU * 22.0 * t).cos())
            .into_iter()
            .map(|x| {
                let y = m.tick(x);
                flux = flux.max(m.core_flux().abs());
                y
            })
            .collect();
        let y = &y[FS / 2..];
        let sat = push_pull::UNGAPPED_CORE.saturation() / 2.0;
        format!(
            "  {name}: H3 {:.2}, peak flux {:.3}\n",
            db(bin(y, 66.0) / bin(y, 22.0)),
            flux / sat
        )
    });
    for bypass in [None, Some(2200e-6)] {
        let mut p = line::Params::line(100e3, 2.0);
        p.voltage_stage.bypass_f = bypass;
        let mut m = Model::Line(Box::new(LineStage::new(p, RATE).expect("line")));
        let h = harmonics(&m.run(&tone(1000.0, 0.0)), 1000.0);
        println!(
            "2 Vrms line stage bypass {bypass:?}: H2 {:.2} H3 {:.2}",
            db(h[1] / h[0]),
            db(h[2] / h[0])
        );
    }
    let c = Case {
        id: "pp_triode_amp",
        resistor: Some(8.0),
    };
    let jobs = [
        (
            "AB1 fixed tube reservoir",
            Params {
                supply: Supply::TubeRectified,
                ..b
            },
        ),
        (
            "A fixed, cathode follower drive",
            Params {
                drive: Drive::CathodeFollower,
                ..a
            },
        ),
    ];
    parallel_map(&jobs, |&(name, p)| {
        burst_with(c, name, Model::Pp(Box::new(pp(p))))
    });
}

// Benchmark CPU time on Linux so competing builds do not inflate solver
// cost by the time this thread spent off-core.
#[cfg(target_os = "linux")]
fn thread_cpu_seconds() -> Option<f64> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the pointer refers to a writable timespec on this stack.
    (unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) } == 0)
        .then_some(time.tv_sec as f64 + time.tv_nsec as f64 * 1e-9)
}

#[cfg(not(target_os = "linux"))]
fn thread_cpu_seconds() -> Option<f64> {
    None
}

fn elapsed(work: impl FnOnce()) -> f64 {
    let wall = Instant::now();
    let start = thread_cpu_seconds();
    work();
    start
        .zip(thread_cpu_seconds())
        .map_or_else(|| wall.elapsed().as_secs_f64(), |(a, b)| b - a)
}

fn cost(case: Case) {
    let mut m = case.circuit();
    let mut l = case.layer();
    let x = signal(0.25, |t| {
        0.28 * (TAU * 80.0 * t).sin()
            + 0.22 * (TAU * 440.0 * t).sin()
            + 0.12 * (TAU * 2100.0 * t).sin()
            + 0.05 * (TAU * 9700.0 * t).sin()
    });
    let (mut c_best, mut l_best) = (f64::INFINITY, f64::INFINITY);
    let mut y = x.clone();
    for _ in 0..5 {
        m.reset();
        c_best = c_best.min(elapsed(|| {
            for &s in &x {
                std::hint::black_box(m.tick(s));
            }
        }));
        l.reset();
        y.copy_from_slice(&x);
        l_best = l_best.min(elapsed(|| {
            for chunk in y.chunks_mut(512) {
                l.process(&mut [chunk]);
            }
            std::hint::black_box(&y);
        }));
    }
    let us = 1e6 / x.len() as f64;
    println!(
        "{}: C {:.3} / L {:.3} us/sample ({:.1}x), {:?} resets/max iterations",
        case.name(),
        c_best * us,
        l_best * us,
        c_best / l_best,
        m.stats()
    );
}

/// Extreme inputs, then recovery and reset checks. Returns a row.
fn robust_model(name: &str, mut m: Model) -> String {
    let mut seed = 123456_u64;
    let mut max: f64 = 0.0;
    let mut bound_hits = 0;
    let reference = m.run(&tone(1000.0, -20.0));
    m.reset();
    for i in 0..FS {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let noise = (seed >> 11) as f64 / (1_u64 << 53) as f64 - 0.5;
        let sample = match i / (FS / 8) {
            0 => {
                if i % (FS / 200) < FS / 400 {
                    100.0
                } else {
                    -100.0
                }
            }
            1 => 200.0 * noise,
            2 => 100.0,
            3 => {
                if i % 2 == 0 {
                    100.0
                } else {
                    -100.0
                }
            }
            4 => [f64::INFINITY, f64::NEG_INFINITY, f64::NAN, 1e300, 0.0][i % 5],
            5 => -100.0,
            6 if i % 163 == 0 => -1e300,
            _ => 0.0,
        };
        let y = m.tick(sample);
        assert!(y.is_finite() && y.abs() <= circuit::OUTPUT_LIMIT);
        max = max.max(y.abs());
        bound_hits += usize::from(y.abs() == circuit::OUTPUT_LIMIT);
    }
    let stress = m.stats();
    // Musical overload: a +12 dBFS 100 Hz square and 1 kHz sine.
    for x in [
        signal(0.5, |t| 4.0 * (TAU * 100.0 * t).sin().signum()),
        tone(1000.0, 12.0),
    ] {
        m.reset();
        for s in x {
            let y = m.tick(s);
            assert!(y.is_finite() && y.abs() <= circuit::OUTPUT_LIMIT);
        }
    }
    let total = m.stats();
    let baseline = bin(steady(&reference), 1000.0);
    // Natural recovery: the cathode-bias and supply reservoirs and the
    // coupling caps discharge on their own time constants.
    let x = signal(2.0, |t| 0.1 * (TAU * 1000.0 * t).cos());
    let recovery = db(bin(steady(&m.run(&x)), 1000.0) / baseline);
    assert!(
        recovery.abs() < 0.1,
        "{name} failed to recover: {recovery} dB"
    );
    m.reset();
    for (&expect, x) in reference.iter().zip(tone(1000.0, -20.0)) {
        assert_eq!(m.tick(x), expect, "{name} reset");
    }
    format!(
        "{name}: peak {max:.3}, {bound_hits} clamp hits; stress {} resets, {} substepped, {} kept; overload {} resets, {} substepped, {} kept; {} max iterations; recovery {recovery:+.4} dB\n",
        stress.0,
        stress.1,
        stress.2,
        total.0 - stress.0,
        total.1 - stress.1,
        total.2 - stress.2,
        total.3
    )
}

/// Every option combination of the push-pull amp, plus the line and OTL
/// cases.
fn robust() {
    use push_pull::{Bias, Drive, Load, Params, Splitter, Supply, Tail};
    let mut jobs: Vec<(String, Params)> = Vec::new();
    for (sname, splitter) in [
        ("LTP-R", Splitter::LongTailedPair(push_pull::RESISTOR_TAIL)),
        ("LTP-CCS", Splitter::LongTailedPair(Tail::CurrentSource)),
        ("split", Splitter::IdealSplit),
    ] {
        for (dname, drive) in [("RC", Drive::RcCoupled), ("CF", Drive::CathodeFollower)] {
            for (bname, bias) in [
                ("fixed", Bias::Fixed),
                (
                    "cathode+C",
                    Bias::Cathode {
                        bypass_f: Some(470e-6),
                    },
                ),
                ("cathode", Bias::Cathode { bypass_f: None }),
            ] {
                for (cname, class_a) in [("A", true), ("AB1", false)] {
                    for (pname, supply) in [
                        ("reg", Supply::Regulated),
                        ("si", Supply::SiliconRectified),
                        ("tube", Supply::TubeRectified),
                    ] {
                        let fbs: &[f64] = if matches!(splitter, Splitter::IdealSplit) {
                            &[0.0]
                        } else {
                            &[0.0, 14.0, 20.0]
                        };
                        for &fb in fbs {
                            for mismatch in [0.0, 1.0] {
                                let load = if mismatch == 0.0 {
                                    Load::Resistor
                                } else {
                                    Load::Speaker
                                };
                                let base = if class_a {
                                    Params::class_a(load)
                                } else {
                                    Params::class_ab1(load)
                                };
                                jobs.push((
                                    format!(
                                        "PP {sname} {dname} {bname} {cname} {pname} fb{fb:.0} mm{mismatch:.0} {load:?}"
                                    ),
                                    Params {
                                        splitter,
                                        drive,
                                        bias,
                                        supply,
                                        mismatch_db: mismatch,
                                        input_stage: true,
                                        ..base
                                    }
                                    .with_feedback(fb),
                                ));
                            }
                        }
                    }
                }
            }
        }
    }
    if let Ok(only) = std::env::var("ROBUST_ONLY") {
        jobs.retain(|(name, _)| name.contains(&only));
    }
    println!("{} push-pull combinations", jobs.len());
    parallel_map(&jobs, |(name, p)| {
        robust_model(name, Model::Pp(Box::new(pp(*p))))
    });
    let cases = cases().collect::<Vec<_>>();
    parallel_map(&cases, |&case| {
        if case.id.starts_with("pp_") {
            return String::new();
        }
        robust_model(&case.name(), case.circuit())
    });
    let p = line::Params::otl(line::Load::Resistor(32.0), 7.5);
    print!(
        "{}",
        robust_model(
            "OTL 32 ohm",
            Model::Line(Box::new(LineStage::new(p, RATE).expect("OTL")))
        )
    );
}

fn main() {
    let sections: Vec<_> = std::env::args().skip(1).collect();
    let enabled = |s: &str| sections.is_empty() || sections.iter().any(|x| x == s);
    let cases = cases().collect::<Vec<_>>();
    type Probe = fn(Case) -> String;
    let rows: [(&str, Probe); 5] = [
        ("response", response),
        ("spectra", spectra),
        ("clip", clip),
        ("burst", burst),
        ("imd", imd),
    ];
    for (name, run) in rows {
        if enabled(name) {
            println!("=== {name} ===");
            parallel_rows(&cases, run);
        }
    }
    if enabled("otl") {
        println!("=== otl ===");
        otl_loads();
    }
    if enabled("decompose") {
        println!("=== decompose ===");
        decompose();
    }
    if enabled("feedback") {
        println!("=== feedback ===");
        feedback();
    }
    if enabled("variants") {
        println!("=== variants ===");
        variants();
    }
    if enabled("cost") {
        println!("=== cost ===");
        for &case in &cases {
            cost(case);
        }
    }
    if enabled("robust") {
        println!("=== robust ===");
        robust();
    }
}

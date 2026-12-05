//! Circuit reference (eng/harm-circuit-mosfet): the `class_a_ss_amp` system
//! as a runtime circuit (zero-feedback class A MOSFET source follower, JFET
//! front end, supply, servo or coupling capacitor, the default speaker as
//! elements) against the layer model on the same signals.
//!
//! ```text
//! cargo run --release -p audivane-dsp-core --example harm_circuit_mosfet -- [section...]
//! ```
//!
//! Sections: `op`, `level`, `freq`, `load`, `clip`, `burst`, `imd`, `hf`,
//! `supply`, `pp`, `lambda`, `cost`, `robust` (none: all).

#[path = "harm_circuit_mosfet/dk.rs"]
#[allow(dead_code)]
mod dk;
#[path = "harm_circuit_mosfet/follower.rs"]
mod follower;

#[path = "../tests/common/harmonics_reference.rs"]
mod reference;

use audivane_dsp_core::Stage;
use audivane_dsp_core::harmonics::Harmonics;
use audivane_dsp_core::harmonics::HarmonicsAnalysisConfig;
use audivane_protocol::{HarmonicSign, HarmonicsLayer, ImpedanceCurve, ImpedancePoint, LoadRef};
use follower::{Amp, Cgd, FrontEnd, Load, Params, Supply, Topology};
use reference::fitted_system;
use std::f64::consts::TAU;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};

const RATE: f64 = 384_000.0;
const WINDOW_S: f64 = 0.25;
const ORDERS: usize = 15;

// ------------------------------------------------------------------ models

enum Model {
    Circuit(Box<Amp>),
    Layer(Box<Harmonics>),
}

impl Model {
    fn run(&mut self, x: &[f64]) -> Vec<f64> {
        match self {
            Model::Circuit(a) => x.iter().map(|&s| a.tick(s)).collect(),
            Model::Layer(h) => {
                let mut y = x.to_vec();
                for c in y.chunks_mut(512) {
                    h.process(&mut [c]);
                }
                y
            }
        }
    }
}

fn flat(ohm: f64) -> LoadRef {
    LoadRef::Curve(ImpedanceCurve {
        name: format!("{ohm} ohm"),
        points: [10.0, 1000.0, 100_000.0]
            .iter()
            .map(|&hz| ImpedancePoint {
                hz,
                ohm,
                deg: Some(0.0),
            })
            .collect(),
    })
}

/// The layer system; `pp`: its layer replaced by the push-pull class A
/// preset's levels (`pp_mosfet_class_a`, from `eng/harm-load-law`).
fn layer_config(load: Load, pp: bool) -> HarmonicsAnalysisConfig {
    let mut cfg = fitted_system("class_a_ss_amp");
    if let Load::Resistive(r) = load {
        let os = cfg.output_stage.as_mut().expect("output stage");
        os.load = Some(flat(r));
    }
    if pp && let HarmonicsLayer::Chebyshev(l) = &mut cfg.layers[0] {
        use HarmonicSign::{Negative as N, Positive as P};
        l.preset = None;
        l.levels_db = [
            Some(-78.6),
            Some(-60.5),
            Some(-102.0),
            Some(-80.9),
            None,
            Some(-98.6),
            None,
            Some(-115.2),
        ];
        l.signs = [N, N, N, N, P, N, P, N];
    }
    cfg
}

fn layer(cfg: &HarmonicsAnalysisConfig, rate: f64) -> Model {
    Model::Layer(Box::new(
        Harmonics::try_analysis(cfg, rate, 1).expect("layer"),
    ))
}

fn params(name: &str, load: Load) -> Params {
    Params {
        load,
        ..Params::preset(name).expect("preset")
    }
}

fn ideal(p: Params) -> Params {
    Params {
        front_end: FrontEnd::Ideal,
        ..p
    }
}

// ----------------------------------------------------------------- signals

fn tone(rate: f64, f: f64, amp: f64, settle: f64) -> (Vec<f64>, usize) {
    let ns = (settle * rate) as usize;
    let nw = (WINDOW_S * rate).round() as usize;
    let fade = (0.03 * rate) as usize;
    let w = TAU * f / rate;
    let x = (0..ns + nw)
        .map(|s| {
            let g = if s < fade {
                0.5 - 0.5 * (std::f64::consts::PI * s as f64 / fade as f64).cos()
            } else {
                1.0
            };
            g * amp * (w * (s as f64 - ns as f64)).cos()
        })
        .collect();
    (x, ns)
}

#[derive(Clone, Copy, Debug, Default)]
struct Ph {
    re: f64,
    im: f64,
}

impl Ph {
    fn mag(self) -> f64 {
        self.re.hypot(self.im)
    }
    fn arg(self) -> f64 {
        self.im.atan2(self.re)
    }
}

fn phasor(seg: &[f64], rate: f64, fk: f64) -> Ph {
    let n = seg.len() as f64;
    let w = TAU * fk / rate;
    let (mut re, mut im) = (0.0, 0.0);
    let mut c = Ph { re: 1.0, im: 0.0 };
    let step = Ph {
        re: w.cos(),
        im: -w.sin(),
    };
    for (i, &s) in seg.iter().enumerate() {
        if i % 4096 == 0 {
            let a = -w * i as f64;
            c = Ph {
                re: a.cos(),
                im: a.sin(),
            };
        }
        re += s * c.re;
        im += s * c.im;
        c = Ph {
            re: c.re * step.re - c.im * step.im,
            im: c.re * step.im + c.im * step.re,
        };
    }
    let sc = if fk == 0.0 { 1.0 / n } else { 2.0 / n };
    Ph {
        re: re * sc,
        im: im * sc,
    }
}

fn phasors(y: &[f64], from: usize, rate: f64, f: f64) -> [Ph; ORDERS + 1] {
    let seg = &y[from..];
    std::array::from_fn(|k| {
        let fk = k as f64 * f;
        if fk >= rate / 2.0 {
            Ph::default()
        } else {
            phasor(seg, rate, fk)
        }
    })
}

struct Tone {
    h: [Ph; ORDERS + 1],
}

impl Tone {
    fn dbc(&self, k: usize) -> f64 {
        20.0 * (self.h[k].mag() / self.h[1].mag()).max(1e-12).log10()
    }
    fn rel_deg(&self, k: usize) -> f64 {
        let d = (self.h[k].arg() - k as f64 * self.h[1].arg()).rem_euclid(TAU);
        let d = if d > std::f64::consts::PI { d - TAU } else { d };
        d.to_degrees()
    }
    fn thd_db(&self) -> f64 {
        let p: f64 = (2..=ORDERS).map(|k| self.h[k].mag().powi(2)).sum();
        10.0 * (p / self.h[1].mag().powi(2)).max(1e-24).log10()
    }
    fn fund_db(&self, amp: f64) -> f64 {
        20.0 * (self.h[1].mag() / amp).log10()
    }
}

fn measure(model: &mut Model, rate: f64, f: f64, dbfs: f64, settle: f64) -> Tone {
    let amp = 10f64.powf(dbfs / 20.0);
    let (x, from) = tone(rate, f, amp, settle);
    let y = model.run(&x);
    Tone {
        h: phasors(&y, from, rate, f),
    }
}

fn db(x: f64) -> f64 {
    20.0 * x.abs().max(1e-12).log10()
}

fn harm_row(t: &Tone) -> String {
    format!(
        "H2 {:6.1} ({:+4.0}) H3 {:6.1} ({:+4.0}) H4 {:6.1} H5 {:6.1} H7 {:6.1} H9 {:6.1} THD {:6.1}",
        t.dbc(2),
        t.rel_deg(2),
        t.dbc(3),
        t.rel_deg(3),
        t.dbc(4),
        t.dbc(5),
        t.dbc(7),
        t.dbc(9),
        t.thd_db()
    )
}

// ------------------------------------------------------------------ threads

fn threads() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get())
}

fn par<T: Send, F: Fn(usize) -> T + Sync>(n: usize, f: F) -> Vec<T> {
    let next = AtomicUsize::new(0);
    let slots: Vec<std::sync::Mutex<Option<T>>> =
        (0..n).map(|_| std::sync::Mutex::new(None)).collect();
    std::thread::scope(|s| {
        for _ in 0..threads().min(n.max(1)) {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= n {
                        break;
                    }
                    let r = f(i);
                    *slots[i].lock().unwrap() = Some(r);
                }
            });
        }
    });
    slots
        .into_iter()
        .map(|s| s.into_inner().unwrap().unwrap())
        .collect()
}

/// Circuits by name, built in parallel.
fn amps(list: &[Params], rate: f64) -> Vec<Amp> {
    par(list.len(), |i| Amp::new(list[i], rate))
}

/// Three models per point: the full circuit, its output stage alone, the
/// layer system.
fn three(full: &Amp, alone: &Amp, cfg: &HarmonicsAnalysisConfig, j: usize) -> Model {
    match j % 3 {
        0 => Model::Circuit(Box::new(full.clone())),
        1 => Model::Circuit(Box::new(alone.clone())),
        _ => layer(cfg, RATE),
    }
}

const TAG3: [&str; 3] = ["circ ", "stage", "layer"];

// ----------------------------------------------------------------- sections

fn section_op() {
    for name in [
        "se_follower",
        "se_follower_unregulated",
        "se_follower_cap",
        "pp_class_a",
    ] {
        let a = Amp::new(params(name, Load::Resistive(8.0)), RATE);
        let v = &a.vals;
        let (vp, vn) = a.rails();
        println!(
            "op {name}: K_n {:.3} A/V^2 (g_m {:.3} S, V_gs {:.3} V){}, z_out {:.3} ohm; JFET R_d {:.0} R_s {:.0}, gate bias {:.2} V; \
             Cgd at idle {:.0} pF; rails {vp:+.2} / {vn:+.2} V (source {:.2} V); gate {:.3} V, out DC {:+.4} V, drive node {:.3} V; \
             I_n {:.3} A, I_p {:.3} A, sink {:.3} A; in scale {:.4} V per unit, servo {:+.4} V",
            v.n.k,
            v.gm_n,
            v.vgs_n,
            if a.params.topology == Topology::PushPull {
                format!(
                    ", K_p {:.3} (g_m {:.3}, V_sg {:.3})",
                    v.p.k, v.gm_p, v.vsg_p
                )
            } else {
                String::new()
            },
            v.z_out,
            v.r_d,
            v.r_sj,
            v.v_gate_bias,
            v.cgd_q * 1e12,
            a.source_peak_v(),
            a.out[follower::O_GATE],
            a.out[follower::O_SRC],
            a.out[follower::O_DRIVE],
            a.dev.i_dev[0],
            a.dev.i_dev[1],
            a.dev.i_dev[2],
            a.in_scale,
            a.servo,
        );
    }
    println!(
        "\nsmall-signal response at -40 dBFS (dB re 1 kHz at 8 ohm): circuit | stage alone | layer"
    );
    let freqs = [10.0, 20.0, 40.0, 100.0, 1000.0, 5000.0, 10000.0, 20000.0];
    for load in [
        Load::Resistive(8.0),
        Load::Resistive(4.0),
        Load::Resistive(16.0),
        Load::Speaker,
    ] {
        let b = amps(
            &[
                params("se_follower", load),
                ideal(params("se_follower", load)),
            ],
            RATE,
        );
        let cfg = layer_config(load, false);
        let rows = par(freqs.len() * 3, |j| {
            let mut m = three(&b[0], &b[1], &cfg, j);
            measure(&mut m, RATE, freqs[j / 3], -40.0, 0.4).fund_db(0.01)
        });
        // Each model against its own 1 kHz (the layer normalises every
        // load to unity there; the circuit's 1 kHz level per load is the
        // first number).
        let k1 = freqs.iter().position(|&f| f == 1000.0).unwrap();
        let mut s = format!(
            "  {load:?} (1 kHz: circuit {:+.3} stage {:+.3} layer {:+.3} dB):",
            rows[3 * k1],
            rows[3 * k1 + 1],
            rows[3 * k1 + 2]
        );
        let mut worst = [0.0f64; 2];
        for (i, f) in freqs.iter().enumerate() {
            let r = |c: usize| rows[3 * i + c] - rows[3 * k1 + c];
            let _ = write!(s, "  {f:.0}: {:+.3}|{:+.3}|{:+.3}", r(0), r(1), r(2));
            worst[0] = worst[0].max((r(0) - r(2)).abs());
            worst[1] = worst[1].max((r(1) - r(2)).abs());
        }
        println!(
            "{s}\n    worst re layer: circuit {:.3} dB, stage alone {:.3} dB",
            worst[0], worst[1]
        );
    }
}

fn section_level() {
    let levels = [-30.0, -20.0, -12.0, -6.0, -3.0, 0.0];
    for load in [Load::Resistive(8.0), Load::Speaker] {
        let b = amps(
            &[
                params("se_follower", load),
                ideal(params("se_follower", load)),
            ],
            RATE,
        );
        let cfg = layer_config(load, false);
        println!(
            "\nlevel sweep, 1 kHz, {load:?} (dBc, phase re fundamental; circ: full amp, stage: output stage alone)"
        );
        let rows = par(levels.len() * 3, |j| {
            let l = levels[j / 3];
            let mut m = three(&b[0], &b[1], &cfg, j);
            let t = measure(&mut m, RATE, 1000.0, l, 0.4);
            format!(
                "{} {:>4.0} dBFS {} gain {:+.2}",
                TAG3[j % 3],
                l,
                harm_row(&t),
                t.fund_db(10f64.powf(l / 20.0))
            )
        });
        for r in rows {
            println!("  {r}");
        }
    }
}

fn section_freq() {
    let freqs = [20.0, 40.0, 100.0, 300.0, 1000.0, 3000.0, 5000.0, 10000.0];
    for load in [Load::Resistive(8.0), Load::Speaker] {
        let b = amps(
            &[
                params("se_follower", load),
                ideal(params("se_follower", load)),
            ],
            RATE,
        );
        let cfg = layer_config(load, false);
        for lvl in [0.0, -12.0] {
            println!("\nfrequency sweep at {lvl} dBFS, {load:?}");
            let rows = par(freqs.len() * 3, |j| {
                let f = freqs[j / 3];
                let mut m = three(&b[0], &b[1], &cfg, j);
                let t = measure(&mut m, RATE, f, lvl, 0.5);
                format!("{} {f:>6.0} Hz {}", TAG3[j % 3], harm_row(&t))
            });
            for r in rows {
                println!("  {r}");
            }
        }
    }
}

/// The speaker's impedance peaks and dips in the bass and midrange.
fn speaker_extrema() -> Vec<(f64, f64, &'static str)> {
    let mut out = Vec::new();
    let mut prev = (0.0, 0.0);
    let mut f = 15.0;
    let mut last_mag = 0.0;
    let mut rising = false;
    while f < 20000.0 {
        let (re, im) = follower::speaker_z(f);
        let m = re.hypot(im);
        if f > 15.0 {
            let r = m > last_mag;
            if f > 16.0 && r != rising {
                out.push((prev.0, prev.1, if rising { "peak" } else { "dip" }));
            }
            rising = r;
        }
        prev = (f, m);
        last_mag = m;
        f *= 1.005;
    }
    out
}

fn section_load() {
    let ext = speaker_extrema();
    println!("\nspeaker impedance extrema (network):");
    for (f, z, k) in &ext {
        println!("  {k} {f:.0} Hz {z:.2} ohm");
    }
    let loads = [
        Load::Resistive(4.0),
        Load::Resistive(8.0),
        Load::Resistive(16.0),
    ];
    let list: Vec<Params> = loads
        .iter()
        .flat_map(|&l| [params("se_follower", l), ideal(params("se_follower", l))])
        .collect();
    let b = amps(&list, RATE);
    for lvl in [-12.0, 0.0] {
        println!(
            "\nload law, 1 kHz {lvl} dBFS (same source; layer engine-features has no load law; law: H2 = H2(8) - 40 log10(R/8), H3 - 60 log10)"
        );
        let rows = par(loads.len() * 3, |j| {
            let li = j / 3;
            let mut m = match j % 3 {
                0 => Model::Circuit(Box::new(b[2 * li].clone())),
                1 => Model::Circuit(Box::new(b[2 * li + 1].clone())),
                _ => layer(&layer_config(loads[li], false), RATE),
            };
            measure(&mut m, RATE, 1000.0, lvl, 0.4)
        });
        let h8 = &rows[3];
        let h8s = &rows[4];
        for (li, l) in loads.iter().enumerate() {
            let r = match l {
                Load::Resistive(r) => *r,
                _ => 8.0,
            };
            let law2 = h8s.dbc(2) - 40.0 * (r / 8.0).log10();
            let law3 = h8s.dbc(3) - 60.0 * (r / 8.0).log10();
            for k in 0..3 {
                let t = &rows[3 * li + k];
                println!(
                    "  {} {r:>4.0} ohm {}   {}",
                    TAG3[k],
                    harm_row(t),
                    if k == 1 {
                        format!("(law from stage at 8: H2 {law2:.1} H3 {law3:.1})")
                    } else {
                        String::new()
                    }
                );
            }
        }
        let _ = h8;
    }
    // On the speaker at its extrema: against 8 ohm at the same frequency.
    let b = amps(
        &[
            params("se_follower", Load::Speaker),
            ideal(params("se_follower", Load::Speaker)),
            params("se_follower", Load::Resistive(8.0)),
            ideal(params("se_follower", Load::Resistive(8.0))),
        ],
        RATE,
    );
    let cfg_s = layer_config(Load::Speaker, false);
    let pts: Vec<(f64, f64)> = ext
        .iter()
        .filter(|(f, _, _)| *f < 2000.0)
        .map(|(f, z, _)| ((f / 4.0).round() * 4.0, *z))
        .collect();
    for lvl in [-12.0, 0.0] {
        println!(
            "\nspeaker extrema at {lvl} dBFS: H2/H3 on the speaker (circ, stage, layer) and the stage on 8 ohm; law prediction from the stage at 8 ohm"
        );
        let rows = par(pts.len() * 4, |j| {
            let (f, _) = pts[j / 4];
            let mut m = match j % 4 {
                0 => Model::Circuit(Box::new(b[0].clone())),
                1 => Model::Circuit(Box::new(b[1].clone())),
                2 => layer(&cfg_s, RATE),
                _ => Model::Circuit(Box::new(b[3].clone())),
            };
            measure(&mut m, RATE, f, lvl, 0.8)
        });
        for (i, (f, _)) in pts.iter().enumerate() {
            let (re, im) = follower::speaker_z(*f);
            let z = re.hypot(im);
            let s8 = &rows[4 * i + 3];
            println!(
                "  {f:>5.0} Hz |Z| {z:5.2}: circ H2 {:6.1} H3 {:6.1} | stage H2 {:6.1} H3 {:6.1} | layer H2 {:6.1} H3 {:6.1} | stage@8 H2 {:6.1} H3 {:6.1} -> law H2 {:6.1} H3 {:6.1}",
                rows[4 * i].dbc(2),
                rows[4 * i].dbc(3),
                rows[4 * i + 1].dbc(2),
                rows[4 * i + 1].dbc(3),
                rows[4 * i + 2].dbc(2),
                rows[4 * i + 2].dbc(3),
                s8.dbc(2),
                s8.dbc(3),
                s8.dbc(2) - 40.0 * (z / 8.0).log10(),
                s8.dbc(3) - 60.0 * (z / 8.0).log10(),
            );
        }
    }
}

/// Output peaks (load volts, both polarities) and device current minimum
/// over the analysis window.
struct Peaks {
    pos: f64,
    neg: f64,
    i_min: f64,
    i_max: f64,
}

fn run_circuit(a: &mut Amp, x: &[f64], from: usize) -> (Vec<f64>, Peaks) {
    let mut y = Vec::with_capacity(x.len());
    let mut p = Peaks {
        pos: f64::MIN,
        neg: f64::MAX,
        i_min: f64::MAX,
        i_max: f64::MIN,
    };
    for (i, &s) in x.iter().enumerate() {
        y.push(a.tick(s));
        if i >= from {
            let v = a.out[follower::O_OUT];
            p.pos = p.pos.max(v);
            p.neg = p.neg.min(v);
            let id = a.dev.i_dev[0];
            p.i_min = p.i_min.min(id);
            p.i_max = p.i_max.max(id);
        }
    }
    (y, p)
}

fn section_clip() {
    let levels = [0.0, 1.0, 2.0, 3.0, 4.0, 6.0, 9.0, 12.0];
    for (name, load) in [
        ("se_follower", Load::Resistive(8.0)),
        ("se_follower", Load::Resistive(4.0)),
        ("se_follower", Load::Resistive(16.0)),
        ("se_follower", Load::Speaker),
        ("se_follower_cap", Load::Resistive(8.0)),
        ("pp_class_a", Load::Resistive(8.0)),
        ("pp_class_a", Load::Resistive(4.0)),
    ] {
        let b = amps(&[params(name, load), ideal(params(name, load))], RATE);
        let cfg = layer_config(load, name.starts_with("pp"));
        println!(
            "\nclipping {name}, 1 kHz, {load:?}: gain re small signal, H2, H3, THD; load peaks V; N drain current range A"
        );
        let rows = par(levels.len() * 3, |j| {
            let l = levels[j / 3];
            let amp = 10f64.powf(l / 20.0);
            let (x, from) = tone(RATE, 1000.0, amp, 0.4);
            if j % 3 < 2 {
                let mut a = b[j % 3].clone();
                let (y, p) = run_circuit(&mut a, &x, from);
                let t = Tone {
                    h: phasors(&y, from, RATE, 1000.0),
                };
                format!(
                    "{} {l:>4.0} dBFS gain {:+6.2} H2 {:6.1} H3 {:6.1} H5 {:6.1} THD {:6.1}  out {:+6.2}/{:+6.2} V  I_d {:.3}..{:.3} A",
                    TAG3[j % 3],
                    t.fund_db(amp),
                    t.dbc(2),
                    t.dbc(3),
                    t.dbc(5),
                    t.thd_db(),
                    p.pos,
                    p.neg,
                    p.i_min,
                    p.i_max
                )
            } else {
                let mut m = layer(&cfg, RATE);
                let y = m.run(&x);
                let t = Tone {
                    h: phasors(&y, from, RATE, 1000.0),
                };
                let pk = y[from..].iter().fold(0.0f64, |a, &b| a.max(b.abs()));
                format!(
                    "layer {l:>4.0} dBFS gain {:+6.2} H2 {:6.1} H3 {:6.1} H5 {:6.1} THD {:6.1}  out peak {:.3} (x12.8 V = {:.2} V)",
                    t.fund_db(amp),
                    t.dbc(2),
                    t.dbc(3),
                    t.dbc(5),
                    t.thd_db(),
                    pk,
                    pk * 12.8
                )
            }
        });
        for r in rows {
            println!("  {r}");
        }
    }
}

fn envelope(y: &[f64], rate: f64, f: f64, frame_s: f64) -> Vec<(f64, f64)> {
    let n = (frame_s * rate) as usize;
    y.chunks(n)
        .filter(|c| c.len() == n)
        .map(|c| {
            let p = phasors(c, 0, rate, f);
            (p[1].mag(), p[2].mag() / p[1].mag().max(1e-30))
        })
        .collect()
}

fn section_burst() {
    let rate = 192_000.0;
    let se8 = params("se_follower", Load::Resistive(8.0));
    let no_prot = Params {
        jfet_bv: f64::INFINITY,
        gate_zener_v: f64::INFINITY,
        ..se8
    };
    let variants: Vec<(&str, Params)> = vec![
        ("se_follower 8 ohm (JFET BV 50 V, gate zener 15 V)", se8),
        ("  no breakdown, no zener (the first version)", no_prot),
        (
            "  JFET BV 40 V",
            Params {
                jfet_bv: 40.0,
                ..se8
            },
        ),
        (
            "  JFET BV 60 V",
            Params {
                jfet_bv: 60.0,
                ..se8
            },
        ),
        (
            "  no gate zener",
            Params {
                gate_zener_v: f64::INFINITY,
                ..se8
            },
        ),
        (
            "se_follower_unregulated 8 ohm",
            params("se_follower_unregulated", Load::Resistive(8.0)),
        ),
        (
            "se_follower_cap 8 ohm",
            params("se_follower_cap", Load::Resistive(8.0)),
        ),
        (
            "se_follower 4 ohm",
            params("se_follower", Load::Resistive(4.0)),
        ),
        (
            "se_follower_cap 4 ohm",
            params("se_follower_cap", Load::Resistive(4.0)),
        ),
        ("se_follower speaker", params("se_follower", Load::Speaker)),
    ];
    let bases = amps(&variants.iter().map(|v| v.1).collect::<Vec<_>>(), rate);
    let levels = [0.0, 6.0, 12.0];
    let rows = par(variants.len() * levels.len(), |j| {
        let burst_db = levels[j % levels.len()];
        let (pre, on, post) = (0.3, 0.3, 2.4);
        let n = ((pre + on + post) * rate) as usize;
        let w = TAU * 1000.0 / rate;
        let hi = 10f64.powf(burst_db / 20.0);
        let mut a = bases[j / levels.len()].clone();
        a.dev.mon = Default::default();
        let mut y = Vec::with_capacity(n);
        let mut vp = Vec::with_capacity(n);
        let mut dc = Vec::with_capacity(n);
        for s in 0..n {
            let t = s as f64 / rate;
            let amp = if t >= pre && t < pre + on { hi } else { 0.1 };
            y.push(a.tick(amp * (w * s as f64).cos()));
            vp.push(a.out[follower::O_VP]);
            dc.push(a.out[follower::O_OUT]);
        }
        let env = envelope(&y, rate, 1000.0, 0.01);
        let rest = env[25].0;
        let fr = (0.01 * rate) as usize;
        let mean = |v: &Vec<f64>, i: usize| v[i * fr..(i + 1) * fr].iter().sum::<f64>() / fr as f64;
        let marks = [
            25usize, 31, 45, 59, 60, 61, 63, 66, 70, 80, 100, 150, 200, 299,
        ];
        let mut s = String::new();
        let mut r = String::from("      +rail V:");
        let mut d = String::from("      load DC V:");
        for &m in &marks {
            let (amp, h2) = env[m];
            let rel = if (30..60).contains(&m) {
                db(amp / (rest * hi / 0.1))
            } else {
                db(amp / rest)
            };
            let _ = write!(s, " {}ms {:+.2}/{:.1}", m * 10, rel, db(h2));
            let _ = write!(r, " {:.2}", mean(&vp, m));
            let _ = write!(d, " {:+.3}", mean(&dc, m));
        }
        let after: Vec<f64> = (60..300).map(|m| mean(&dc, m)).collect();
        let hi_dc = after.iter().cloned().fold(f64::MIN, f64::max);
        let lo_dc = after.iter().cloned().fold(f64::MAX, f64::min);
        let m = a.dev.mon;
        format!(
            "burst +{burst_db} dBFS (300 ms) on -20 dBFS 1 kHz: gain dB / H2 dBc\n     {s}\n{r}\n{d}\n      after the burst: load DC at 100 ms {:+.2} V, max {hi_dc:+.2}, min {lo_dc:+.2}; \
             stress: JFET v_dg max {:.1} V, v_sg max {:.1} V, gate current {:+.2}..{:+.2} mA; output |v_gs| max {:.1} V, zener {:.1} mA; solve: rescued {:?}, held {}",
            mean(&dc, 70),
            m.j_vdg_max,
            m.j_vsg_max,
            m.j_ig_min * 1e3,
            m.j_ig_max * 1e3,
            m.vgs_max,
            m.zener_i_max * 1e3,
            a.solve.rescued,
            a.solve.held,
        )
    });
    for (v, (name, _)) in variants.iter().enumerate() {
        println!("\n== {name}");
        for k in 0..levels.len() {
            println!("{}", rows[v * levels.len() + k]);
        }
    }
}

fn two_tone(rate: f64, f1: f64, f2: f64, a1: f64, a2: f64) -> (Vec<f64>, usize) {
    let ns = (0.6 * rate) as usize;
    let nw = (WINDOW_S * rate) as usize;
    let fade = (0.03 * rate) as usize;
    let x = (0..ns + nw)
        .map(|s| {
            let g = if s < fade {
                0.5 - 0.5 * (std::f64::consts::PI * s as f64 / fade as f64).cos()
            } else {
                1.0
            };
            let t = s as f64 / rate;
            g * (a1 * (TAU * f1 * t).cos() + a2 * (TAU * f2 * t).cos())
        })
        .collect();
    (x, ns)
}

fn imd_of(y: &[f64], from: usize, rate: f64, smpte: bool) -> String {
    let at = |f: f64| phasor(&y[from..], rate, f).mag();
    if smpte {
        let (f1, f2) = (60.0, 7000.0);
        let c = at(f2);
        let side: f64 = (1..=3)
            .map(|n| at(f2 - n as f64 * f1).powi(2) + at(f2 + n as f64 * f1).powi(2))
            .sum();
        format!("SMPTE {:6.1} dB", 10.0 * (side / (c * c)).log10())
    } else {
        let c = at(20000.0);
        format!(
            "CCIF d2 {:6.1} d3 {:6.1} dB",
            db(at(1000.0) / c),
            db(at(18000.0).hypot(at(21000.0)) / c)
        )
    }
}

fn section_imd() {
    for load in [Load::Resistive(8.0), Load::Speaker] {
        let b = amps(
            &[
                params("se_follower", load),
                ideal(params("se_follower", load)),
                Params {
                    cgd: Cgd::Linear,
                    ..params("se_follower", load)
                },
            ],
            RATE,
        );
        let cfg = layer_config(load, false);
        for peak_db in [-12.0, 0.0] {
            let rows = par(8, |j| {
                let smpte = j < 4;
                let peak = 10f64.powf(peak_db / 20.0);
                let (x, from) = if smpte {
                    two_tone(RATE, 60.0, 7000.0, 0.8 * peak, 0.2 * peak)
                } else {
                    two_tone(RATE, 19000.0, 20000.0, 0.5 * peak, 0.5 * peak)
                };
                let mut m = match j % 4 {
                    0 => Model::Circuit(Box::new(b[0].clone())),
                    1 => Model::Circuit(Box::new(b[1].clone())),
                    2 => Model::Circuit(Box::new(b[2].clone())),
                    _ => layer(&cfg, RATE),
                };
                imd_of(&m.run(&x), from, RATE, smpte)
            });
            println!(
                "\nIMD {load:?} at {peak_db} dBFS peak (circ | stage | circ linear Cgd | layer):\n  {} | {} | {} | {}\n  {} | {} | {} | {}",
                rows[0], rows[1], rows[2], rows[3], rows[4], rows[5], rows[6], rows[7]
            );
        }
    }
}

/// The front end into the gate capacitances: HF harmonics with Cgd
/// nonlinear, linear, off.
fn section_hf() {
    let load = Load::Resistive(8.0);
    let variants = [
        ("JFET, Cgd nonlinear", params("se_follower", load)),
        (
            "JFET, Cgd linear",
            Params {
                cgd: Cgd::Linear,
                ..params("se_follower", load)
            },
        ),
        (
            "JFET, Cgd off",
            Params {
                cgd: Cgd::Off,
                ..params("se_follower", load)
            },
        ),
        ("ideal, Cgd nonlinear", ideal(params("se_follower", load))),
    ];
    let b = amps(&variants.map(|v| v.1), RATE);
    let freqs = [1000.0, 5000.0, 10000.0, 15000.0, 20000.0];
    println!("\nHF: harmonics at 0 dBFS into 8 ohm, and the -40 dBFS response (dB re 1 kHz)");
    let rows = par(variants.len() * freqs.len() * 2, |j| {
        let v = j / (freqs.len() * 2);
        let f = freqs[(j / 2) % freqs.len()];
        let mut m = Model::Circuit(Box::new(b[v].clone()));
        if j % 2 == 0 {
            let t = measure(&mut m, RATE, f, 0.0, 0.3);
            format!(
                "H2 {:6.1} H3 {:6.1} THD {:6.1}",
                t.dbc(2),
                t.dbc(3),
                t.thd_db()
            )
        } else {
            format!(
                "{:+.3} dB",
                measure(&mut m, RATE, f, -40.0, 0.3).fund_db(0.01)
            )
        }
    });
    for (v, (name, _)) in variants.iter().enumerate() {
        let mut s = format!("  {name:<22}");
        for (i, f) in freqs.iter().enumerate() {
            let k = v * freqs.len() * 2 + i * 2;
            let _ = write!(s, " | {f:.0}: {} resp {}", rows[k], rows[k + 1]);
        }
        println!("{s}");
    }
}

fn section_supply() {
    let load = Load::Resistive(8.0);
    let variants = [
        ("regulated", params("se_follower", load)),
        (
            "unregulated, averaged",
            Params {
                supply: Supply::Unregulated { mains_hz: None },
                ..params("se_follower", load)
            },
        ),
        (
            "unregulated, mains",
            params("se_follower_unregulated", load),
        ),
        ("unregulated, mains, cap", params("se_follower_cap", load)),
        (
            "pp unregulated, mains",
            Params {
                supply: Supply::Unregulated {
                    mains_hz: Some(50.0),
                },
                ..params("pp_class_a", load)
            },
        ),
    ];
    let b = amps(&variants.map(|v| v.1), RATE);
    println!("\nsupply: idle hum (dBFS re the rated 12.8 V peak), rail ripple, THD");
    let pts = [(1000.0, 0.0), (40.0, 0.0), (1000.0, 1.0), (40.0, 1.0)];
    let rows = par(variants.len() * (pts.len() + 1), |j| {
        let v = j / (pts.len() + 1);
        let k = j % (pts.len() + 1);
        let mut a = b[v].clone();
        if k == 0 {
            // Idle: 1 s, lines at 100 and 200 Hz (and 50, 150).
            let n = (1.0 * RATE) as usize;
            let mut y = Vec::with_capacity(n);
            let (mut lo, mut hi) = (f64::MAX, f64::MIN);
            for _ in 0..n {
                y.push(a.tick(0.0));
                let r = a.out[follower::O_VP];
                lo = lo.min(r);
                hi = hi.max(r);
            }
            let seg = &y[n / 2..];
            format!(
                "hum 50 {:6.1} 100 {:6.1} 150 {:6.1} 200 {:6.1} dBFS, +rail ripple {:.3} V pp",
                db(phasor(seg, RATE, 50.0).mag()),
                db(phasor(seg, RATE, 100.0).mag()),
                db(phasor(seg, RATE, 150.0).mag()),
                db(phasor(seg, RATE, 200.0).mag()),
                hi - lo
            )
        } else {
            let (f, l) = pts[k - 1];
            let mut m = Model::Circuit(Box::new(a));
            let t = measure(&mut m, RATE, f, l, 0.6);
            format!(
                "{f:.0} Hz {l:+.0}: H2 {:6.1} H3 {:6.1} THD {:6.1}",
                t.dbc(2),
                t.dbc(3),
                t.thd_db()
            )
        }
    });
    for (v, (name, _)) in variants.iter().enumerate() {
        let k = v * (pts.len() + 1);
        println!("  {name:<24} {}", rows[k]);
        println!(
            "  {:<24} {}",
            "",
            rows[k + 1..k + 1 + pts.len()].join(" | ")
        );
    }
}

fn section_pp() {
    let levels = [-30.0, -20.0, -12.0, -6.0, 0.0];
    for load in [Load::Resistive(8.0), Load::Resistive(4.0), Load::Speaker] {
        let b = amps(
            &[
                params("pp_class_a", load),
                ideal(params("pp_class_a", load)),
            ],
            RATE,
        );
        let cfg = layer_config(load, true);
        println!("\npush-pull class A, 1 kHz, {load:?} (layer: pp_mosfet_class_a levels)");
        let rows = par(levels.len() * 3, |j| {
            let l = levels[j / 3];
            let mut m = three(&b[0], &b[1], &cfg, j);
            let t = measure(&mut m, RATE, 1000.0, l, 0.4);
            format!("{} {:>4.0} dBFS {}", TAG3[j % 3], l, harm_row(&t))
        });
        for r in rows {
            println!("  {r}");
        }
    }
}

fn section_lambda() {
    let load = Load::Resistive(8.0);
    let ls = [0.0, 0.002, 0.005, 0.01];
    let list: Vec<Params> = ls
        .iter()
        .map(|&lambda| Params {
            lambda,
            ..ideal(params("se_follower", load))
        })
        .collect();
    let b = amps(&list, RATE);
    println!("\noutput device lambda (stage alone, 8 ohm, 1 kHz)");
    let rows = par(ls.len() * 2, |j| {
        let mut m = Model::Circuit(Box::new(b[j / 2].clone()));
        let l = if j % 2 == 0 { -12.0 } else { 0.0 };
        let t = measure(&mut m, RATE, 1000.0, l, 0.4);
        format!("{l:+.0} dBFS {}", harm_row(&t))
    });
    for (i, l) in ls.iter().enumerate() {
        println!("  lambda {l:.3}: {} | {}", rows[2 * i], rows[2 * i + 1]);
    }
}

fn section_cost() {
    println!("\ncost per channel (one core), music-like input at about -6 dBFS peak:");
    for rate in [96_000.0, 192_000.0, 384_000.0] {
        for (name, load) in [
            ("se_follower", Load::Resistive(8.0)),
            ("se_follower", Load::Speaker),
            ("se_follower_unregulated", Load::Speaker),
            ("pp_class_a", Load::Speaker),
        ] {
            let a = Amp::new(params(name, load), rate);
            let n = (0.5 * rate) as usize;
            let mut seed = 0x1234_5678u64;
            let x: Vec<f64> = (0..n)
                .map(|s| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    let noise = (seed >> 11) as f64 / (1u64 << 53) as f64 - 0.5;
                    let t = s as f64 / rate;
                    0.25 * (TAU * 55.0 * t).sin()
                        + 0.15 * (TAU * 440.0 * t).sin()
                        + 0.08 * (TAU * 3520.0 * t).sin()
                        + 0.05 * noise
                })
                .collect();
            let mut el = f64::MAX;
            let mut acc = 0.0;
            let mut st = Default::default();
            for _ in 0..5 {
                let mut b = a.clone();
                b.dk.stats = Default::default();
                let t0 = std::time::Instant::now();
                for &s in &x {
                    acc += b.tick(s);
                }
                el = el.min(t0.elapsed().as_secs_f64());
                st = b.dk.stats;
            }
            let st: dk::Stats = st;
            println!(
                "  {:>5.0} kHz {name:<24} {load:?}: {:6.1} ns/sample, {:.3} s per audio s, Newton {:.2} it/sample (max {}, failures {})  [{acc:.1e}]",
                rate / 1000.0,
                el / n as f64 * 1e9,
                el / 0.5,
                st.iterations as f64 / st.samples as f64,
                st.max_iterations,
                st.failures,
            );
        }
    }
    let cfg = layer_config(Load::Speaker, false);
    for rate in [96_000.0, 384_000.0] {
        let mut h = Harmonics::try_analysis(&cfg, rate, 1).expect("layer");
        let n = (0.5 * rate) as usize;
        let x: Vec<f64> = (0..n).map(|s| 0.3 * (s as f64 * 0.01).sin()).collect();
        let mut el = f64::MAX;
        for _ in 0..5 {
            let mut y = x.clone();
            let t0 = std::time::Instant::now();
            for c in y.chunks_mut(512) {
                h.process(&mut [c]);
            }
            el = el.min(t0.elapsed().as_secs_f64());
        }
        println!(
            "  layer at {:.0} kHz: {:.4} s per audio s",
            rate / 1000.0,
            el / 0.5
        );
    }
    println!("  cores: {}", threads());
}

/// An input signal by (sample index, rate).
type Probe = Box<dyn Fn(usize, f64) -> f64 + Sync>;

fn noise(s: usize) -> f64 {
    let mut z = (s as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    z ^= z >> 31;
    z = z.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z ^= z >> 29;
    (z >> 11) as f64 / (1u64 << 53) as f64 - 0.5
}

fn section_robust() {
    let cases: Vec<(&str, Probe)> = vec![
        (
            "20 Hz square +40 dBFS",
            Box::new(|s, r| {
                if ((s as f64 * 40.0 / r) as u64).is_multiple_of(2) {
                    100.0
                } else {
                    -100.0
                }
            }),
        ),
        ("white noise +20 dBFS", Box::new(|s, _| noise(s) * 20.0)),
        (
            "two-level noise +20 dBFS",
            Box::new(|s, _| if noise(s) >= 0.0 { 10.0 } else { -10.0 }),
        ),
        ("DC step +100", Box::new(|_, _| 100.0)),
        (
            "Nyquist +1",
            Box::new(|s, _| if s % 2 == 0 { 1.0 } else { -1.0 }),
        ),
        (
            "20 kHz +12 dBFS",
            Box::new(|s, r| 4.0 * (TAU * 20000.0 * s as f64 / r).sin()),
        ),
        (
            "20 kHz +18 dBFS",
            Box::new(|s, r| 7.94 * (TAU * 20000.0 * s as f64 / r).sin()),
        ),
        (
            "NaN burst in a 1k tone",
            Box::new(|s, r| {
                if (1000..1100).contains(&s) {
                    f64::NAN
                } else {
                    (TAU * 1000.0 * s as f64 / r).sin()
                }
            }),
        ),
        (
            "Inf burst",
            Box::new(|s, _| {
                if (1000..1010).contains(&s) {
                    f64::INFINITY
                } else {
                    0.0
                }
            }),
        ),
        (
            "1e6 impulse",
            Box::new(|s, _| if s == 1000 { 1e6 } else { 0.0 }),
        ),
        (
            "1e300 impulse",
            Box::new(|s, _| if s == 1000 { 1e300 } else { 0.0 }),
        ),
        (
            "-1e300 impulse",
            Box::new(|s, _| if s == 1000 { -1e300 } else { 0.0 }),
        ),
    ];
    let configs = [
        ("se_follower", 192_000.0),
        ("se_follower_cap", 192_000.0),
        ("pp_class_a", 192_000.0),
        ("se_follower", 384_000.0),
        ("se_follower_cap", 384_000.0),
        ("pp_class_a", 384_000.0),
    ];
    // The fine reference: the same circuit at 8x the rate (cap 200, its
    // sources interpolated linearly, as the substeps do), read every 8th
    // sample.
    const OS: usize = 8;
    let bases = par(configs.len() * 2, |i| {
        let (name, rate) = configs[i / 2];
        let r = if i % 2 == 0 { rate } else { rate * OS as f64 };
        Amp::new(params(name, Load::Speaker), r)
    });
    {
        let a = &bases[0];
        let _ = &bases[1];
        println!(
            "\ninput limiter (limit {} = +18 dBFS): 1e300 -> {:+.4}, -1e300 -> {:+.4}, 1e6 -> {:+.4}, 8 -> {:+.4}, 4 -> {:+.4}, 2 -> {:+.6}, NaN -> {}",
            a.in_limit,
            a.limit(1e300),
            a.limit(-1e300),
            a.limit(1e6),
            a.limit(8.0),
            a.limit(4.0),
            a.limit(2.0),
            a.limit(f64::NAN)
        );
    }
    let nc = cases.len();
    // Each case runs three ways: the default (cap 16, then substeps), cap
    // 200 at the same rate, and the fine reference. Deviations in load
    // volts against the fine one.
    let rows = par(configs.len() * nc * 3, |j| {
        let ci = j / (nc * 3);
        let k = (j / 3) % nc;
        let way = j % 3;
        let rate = configs[ci].1;
        if way == 2 {
            let mut a = bases[2 * ci + 1].clone();
            a.set_max_iter(200);
            let f = &cases[k].1;
            let n = (1.0 * rate) as usize;
            let mut y = Vec::with_capacity(n);
            for s in 0..n {
                // Coarse sample s ends at input s: interpolate from s - 1.
                let x0 = if s == 0 { 0.0 } else { f(s - 1, rate) };
                let x1 = f(s, rate);
                // Non-finite samples stay as they are (the limiter zeroes them).
                let mut v = 0.0;
                for q in 1..=OS {
                    let t = q as f64 / OS as f64;
                    let x = if x0.is_finite() && x1.is_finite() {
                        x0 + t * (x1 - x0)
                    } else {
                        x1
                    };
                    // The sample at the end of each output interval.
                    v = a.tick(x) * 12.8;
                }
                y.push(v);
            }
            return (y, a.solve, a.dk.stats.max_iterations, 0.0, 0.0, 0.0);
        }
        let mut a = bases[2 * ci].clone();
        if way == 1 {
            a.set_max_iter(200);
        }
        a.dk.stats = Default::default();
        a.solve = Default::default();
        let f = &cases[k].1;
        let n = (1.0 * rate) as usize;
        let mut y = Vec::with_capacity(n);
        for s in 0..n {
            y.push(a.tick(f(s, rate)) * 12.8);
        }
        for _ in 0..3 * n {
            a.tick(0.0);
        }
        let solve = a.solve;
        let iters = a.dk.stats.max_iterations;
        let dc = a.out[follower::O_OUT];
        let mut m = Model::Circuit(Box::new(a));
        let t = measure(&mut m, rate, 1000.0, -20.0, 0.2);
        (y, solve, iters, dc, t.fund_db(0.1), t.dbc(2))
    });
    for (ci, (name, rate)) in configs.iter().enumerate() {
        println!(
            "\nrobustness ({name}, speaker, {:.0} kHz, cap {} then substeps h/2..h/8): peak V, solve counts, deviation from the fine reference (8x rate)",
            rate / 1000.0,
            follower::MAX_ITER
        );
        for (k, (cname, _)) in cases.iter().enumerate() {
            let (y, st, it, dc, g, h2) = &rows[(ci * nc + k) * 3];
            let (yr, str_, _, _, _, _) = &rows[(ci * nc + k) * 3 + 1];
            let (yf, _, _, _, _, _) = &rows[(ci * nc + k) * 3 + 2];
            let finite = y.iter().all(|v| v.is_finite());
            let peak = y.iter().fold(0.0f64, |a, &b| a.max(b.abs()));
            let dev = |a: &Vec<f64>| {
                let (mut mx, mut ss) = (0.0f64, 0.0);
                for (p, q) in a.iter().zip(yf) {
                    mx = mx.max((p - q).abs());
                    ss += (p - q).powi(2);
                }
                (mx, (ss / a.len() as f64).sqrt())
            };
            let (d_max, d_rms) = dev(y);
            let (r_max, r_rms) = dev(yr);
            println!(
                "  {cname:<26} finite {finite}, peak {peak:6.2} V, Newton max {it}, rescued {:?} held {}; vs fine: max {d_max:.2} rms {d_rms:.3} V (cap 200: max {r_max:.2} rms {r_rms:.3}, rescued {:?} held {}); after 3 s: load DC {dc:+.3} V, -20 dBFS gain {g:+.2} dB H2 {h2:.1}",
                st.rescued, st.held, str_.rescued, str_.held
            );
        }
    }
}

/// Push-pull refit for the preset generator: the stage alone (shared-node
/// complementary pair, source resistors, ideal driver through the 220 ohm
/// stopper) at 1 kHz, its harmonics against level and the device choices
/// they depend on.
fn section_ppfit() {
    let load = Load::Resistive(8.0);
    let base = ideal(params("pp_class_a", load));
    let variants: Vec<(&str, Params)> = vec![
        (
            "default (Rs 0.1, mismatch 0.5 dB, lambda 0.002, Cgd nonlinear)",
            base,
        ),
        (
            "Cgd linear",
            Params {
                cgd: Cgd::Linear,
                ..base
            },
        ),
        (
            "lambda 0",
            Params {
                lambda: 0.0,
                ..base
            },
        ),
        (
            "lambda 0.01",
            Params {
                lambda: 0.01,
                ..base
            },
        ),
        (
            "lambda 0, Cgd linear",
            Params {
                lambda: 0.0,
                cgd: Cgd::Linear,
                ..base
            },
        ),
        (
            "mismatch 0 dB",
            Params {
                pp_mismatch_db: 0.0,
                ..base
            },
        ),
        (
            "mismatch 1 dB",
            Params {
                pp_mismatch_db: 1.0,
                ..base
            },
        ),
        (
            "Rs 0.33 ohm",
            Params {
                pp_rs: 0.33,
                ..base
            },
        ),
        ("Rs 0 ohm", Params { pp_rs: 0.0, ..base }),
        ("full amp (JFET driver)", params("pp_class_a", load)),
        ("4 ohm", ideal(params("pp_class_a", Load::Resistive(4.0)))),
    ];
    let b = amps(&variants.iter().map(|v| v.1).collect::<Vec<_>>(), RATE);
    let levels = [-12.0, -6.0, 0.0];
    let rows = par(variants.len() * levels.len(), |j| {
        let mut m = Model::Circuit(Box::new(b[j / levels.len()].clone()));
        let l = levels[j % levels.len()];
        let t = measure(&mut m, RATE, 1000.0, l, 0.4);
        let mut s = format!("{l:+4.0} dBFS");
        for k in 2..=9 {
            let _ = write!(s, " H{k} {:6.1} ({:+4.0})", t.dbc(k), t.rel_deg(k));
        }
        s
    });
    println!(
        "\npush-pull refit, stage alone, 1 kHz, 8 ohm unless noted (dBc, phase re fundamental)"
    );
    for (v, (name, p)) in variants.iter().enumerate() {
        let vals = follower::values(p);
        println!(
            "  {name}: K_n {:.3} K_p {:.3} A/V^2, z_out {:.3} ohm",
            vals.n.k, vals.p.k, vals.z_out
        );
        for k in 0..levels.len() {
            println!("      {}", rows[v * levels.len() + k]);
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let all = args.is_empty();
    let on = |s: &str| all || args.iter().any(|a| a == s);
    let t = std::time::Instant::now();
    let sections: [(&str, fn()); 14] = [
        ("op", section_op),
        ("level", section_level),
        ("freq", section_freq),
        ("load", section_load),
        ("clip", section_clip),
        ("burst", section_burst),
        ("imd", section_imd),
        ("hf", section_hf),
        ("supply", section_supply),
        ("pp", section_pp),
        ("ppfit", section_ppfit),
        ("lambda", section_lambda),
        ("cost", section_cost),
        ("robust", section_robust),
    ];
    for (name, f) in sections {
        if on(name) {
            let t0 = std::time::Instant::now();
            f();
            eprintln!("[{name}: {:.1} s]", t0.elapsed().as_secs_f64());
        }
    }
    eprintln!("[total {:.1} s]", t.elapsed().as_secs_f64());
}

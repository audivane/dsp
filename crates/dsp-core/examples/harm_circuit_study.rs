//! Study (eng/harm-circuit-study): the `set_amp` system as a runtime
//! circuit (nodal DK method, Koren triodes, grid current, coupling
//! capacitor, supply, saturating output transformer, the default speaker
//! as elements) against the layer model on the same signals.
//!
//! ```text
//! cargo run --release -p audivane-dsp-core --example harm_circuit_study -- [section...]
//! ```
//!
//! Sections: `op`, `level`, `freq`, `core`, `burst`, `imd`, `clip`,
//! `follow`, `supply`, `rates`, `cost`, `robust` (none: all).

#[path = "harm_circuit_study/dk.rs"]
mod dk;
#[path = "harm_circuit_study/set_amp.rs"]
mod set_amp;

#[path = "../tests/common/harmonics_reference.rs"]
mod reference;

use audivane_dsp_core::Stage;
use audivane_dsp_core::harmonics::Harmonics;
use audivane_dsp_core::harmonics::HarmonicsAnalysisConfig;
use audivane_protocol::{DriveFollow, HarmonicsLayer, ImpedanceCurve, ImpedancePoint, LoadRef};
use reference::fitted_system;
use set_amp::{Amp, Bias, Load, Options, Rectifier, Supply};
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

fn layer_config(load: Load) -> HarmonicsAnalysisConfig {
    let mut cfg = fitted_system("set_amp");
    if load == Load::Resistive {
        let os = cfg.output_stage.as_mut().expect("output stage");
        os.load = Some(LoadRef::Curve(ImpedanceCurve {
            name: "8 ohm".into(),
            points: [10.0, 1000.0, 100_000.0]
                .iter()
                .map(|&hz| ImpedancePoint {
                    hz,
                    ohm: 8.0,
                    deg: Some(0.0),
                })
                .collect(),
        }));
    }
    cfg
}

fn layer(cfg: &HarmonicsAnalysisConfig, rate: f64) -> Model {
    let h = Harmonics::try_analysis(cfg, rate, 1).expect("layer stage");
    Model::Layer(Box::new(h))
}

// ----------------------------------------------------------------- signals

/// `A cos(w t)` with a 30 ms raised-cosine fade-in; `settle` then `window`
/// seconds (the window holds whole cycles when `f` is a multiple of 4 Hz).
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
    fn sub(self, o: Ph) -> Ph {
        Ph {
            re: self.re - o.re,
            im: self.im - o.im,
        }
    }
}

/// Phasors of `y[from..]` at `k f`, k = 0..=ORDERS (0 where above Nyquist).
fn phasors(y: &[f64], from: usize, rate: f64, f: f64) -> [Ph; ORDERS + 1] {
    let seg = &y[from..];
    let n = seg.len() as f64;
    std::array::from_fn(|k| {
        let fk = k as f64 * f;
        if fk >= rate / 2.0 {
            return Ph::default();
        }
        let w = TAU * fk / rate;
        let (mut re, mut im) = (0.0, 0.0);
        // Rotating phasor (recurrence re-anchored every 4096 samples).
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
        let sc = if k == 0 { 1.0 / n } else { 2.0 / n };
        Ph {
            re: re * sc,
            im: im * sc,
        }
    })
}

/// Harmonic levels dBc (index k), THD dB (H2..H15) and the fundamental.
struct Tone {
    h: [Ph; ORDERS + 1],
}

impl Tone {
    fn dbc(&self, k: usize) -> f64 {
        let m = self.h[k].mag() / self.h[1].mag();
        20.0 * m.max(1e-12).log10()
    }
    /// Phase of harmonic k against the fundamental's k-th multiple, degrees.
    fn rel_deg(&self, k: usize) -> f64 {
        let d = self.h[k].arg() - k as f64 * self.h[1].arg();
        let d = d.rem_euclid(TAU);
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

// ------------------------------------------------------------------ threads

fn threads() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get())
}

/// Run `jobs` on a pool sized from the CPU count, results in order.
fn par<T: Send, F: Fn(usize) -> T + Sync>(n: usize, f: F) -> Vec<T> {
    let next = AtomicUsize::new(0);
    let mut out: Vec<Option<T>> = (0..n).map(|_| None).collect();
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
    for (o, s) in out.iter_mut().zip(slots) {
        *o = s.into_inner().unwrap();
    }
    out.into_iter().map(|o| o.unwrap()).collect()
}

fn circuit(opt: Options, rate: f64) -> Amp {
    Amp::new(opt, rate)
}

fn opts(load: Load) -> Options {
    Options {
        load,
        ..Options::default()
    }
}

// ----------------------------------------------------------------- sections

fn section_op() {
    for load in [Load::Resistive, Load::Speaker] {
        let a = circuit(opts(load), RATE);
        let v = &a.vals;
        println!(
            "op ({load:?}): Iq {:.1} mA, rp {:.0} ohm, R_pri {:.0} ohm, Lm {:.2} H, Lk {:.2} mH, \
             Cw {:.1} pF, B+ {:.1} V, driver Iq {:.2} mA; core lambda_s {:.3} Wb-t, \
             lambda_dc {:.3}; driver grid {:.3} V peak at 0 dBFS; out scale {:.4e}",
            v.iq_power * 1e3,
            v.rp,
            v.r_pri,
            v.lm_ss,
            v.lk * 1e3,
            v.cw * 1e12,
            v.bplus,
            v.iq_driver * 1e3,
            v.core.lambda_s,
            a.dev.lam,
            a.in_scale,
            a.out_scale
        );
        println!(
            "   settled: Vgk {:.2} V, Vpk {:.2} V, B+ {:.2} V",
            a.out[set_amp::O_VGK],
            a.out[set_amp::O_VPK],
            a.out[set_amp::O_BPLUS]
        );
    }
    // Small-signal response, circuit vs layer, both loads.
    println!("\nsmall-signal response at -40 dBFS (dB re 1 kHz): circuit | layer");
    let freqs = [10.0, 20.0, 40.0, 100.0, 1000.0, 5000.0, 10000.0, 20000.0];
    for load in [Load::Resistive, Load::Speaker] {
        let base = circuit(opts(load), RATE);
        let cfg = layer_config(load);
        let rows = par(freqs.len() * 2, |j| {
            let f = freqs[j / 2];
            let mut m = if j % 2 == 0 {
                Model::Circuit(Box::new(base.clone()))
            } else {
                layer(&cfg, RATE)
            };
            measure(&mut m, RATE, f, -40.0, 0.5).fund_db(0.01)
        });
        let mut c = Model::Circuit(Box::new(base.clone()));
        let mut l = layer(&cfg, RATE);
        println!(
            "  {load:?}: 1 kHz fundamental phase re input: circuit {:+.1} deg, layer {:+.1} deg",
            measure(&mut c, RATE, 1000.0, -40.0, 0.2).h[1]
                .arg()
                .to_degrees(),
            measure(&mut l, RATE, 1000.0, -40.0, 0.2).h[1]
                .arg()
                .to_degrees()
        );
        let mut s = format!("  {load:?}:");
        for (i, f) in freqs.iter().enumerate() {
            let _ = write!(s, "  {f:.0}: {:+.2}|{:+.2}", rows[2 * i], rows[2 * i + 1]);
        }
        println!("{s}");
    }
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

fn section_level() {
    let levels: Vec<f64> = match std::env::var("LEVELS") {
        Ok(v) => v.split(',').filter_map(|x| x.parse().ok()).collect(),
        Err(_) => vec![-30.0, -20.0, -12.0, -6.0, -3.0, 0.0, 3.0, 5.0],
    };
    for load in [Load::Resistive, Load::Speaker] {
        let base = circuit(opts(load), RATE);
        let cfg = layer_config(load);
        println!("\nlevel sweep, 1 kHz, {load:?} (dBc, phase re fundamental in brackets)");
        let rows = par(levels.len() * 2, |j| {
            let l = levels[j / 2];
            let mut m = if j % 2 == 0 {
                Model::Circuit(Box::new(base.clone()))
            } else {
                layer(&cfg, RATE)
            };
            let t = measure(&mut m, RATE, 1000.0, l, 0.4);
            format!(
                "{:>6.0} dBFS {} gain {:+.2}",
                l,
                harm_row(&t),
                t.fund_db(10f64.powf(l / 20.0))
            )
        });
        for (i, r) in rows.iter().enumerate() {
            println!("  {} {r}", if i % 2 == 0 { "circ " } else { "layer" });
        }
    }
}

fn section_freq() {
    let freqs = [
        20.0, 40.0, 60.0, 100.0, 300.0, 1000.0, 3000.0, 5000.0, 10000.0,
    ];
    for load in [Load::Resistive, Load::Speaker] {
        let base = circuit(opts(load), RATE);
        let cfg = layer_config(load);
        for lvl in [0.0, -12.0] {
            println!("\nfrequency sweep at {lvl} dBFS, {load:?}");
            let rows = par(freqs.len() * 2, |j| {
                let f = freqs[j / 2];
                let mut m = if j % 2 == 0 {
                    Model::Circuit(Box::new(base.clone()))
                } else {
                    layer(&cfg, RATE)
                };
                let t = measure(&mut m, RATE, f, lvl, 0.6);
                format!("{f:>6.0} Hz {}", harm_row(&t))
            });
            for (i, r) in rows.iter().enumerate() {
                println!("  {} {r}", if i % 2 == 0 { "circ " } else { "layer" });
            }
        }
    }
}

/// The core's own contribution: the phasor difference between the circuit
/// with its saturating core and with a linear one (same small-signal
/// inductance), and the layer system with and without its flux layer.
fn section_core() {
    for load in [Load::Resistive, Load::Speaker] {
        section_core_into(load);
    }
}

fn section_core_into(load: Load) {
    let sat = circuit(opts(load), RATE);
    let lin = circuit(
        Options {
            gap_share: 1.0,
            ..opts(load)
        },
        RATE,
    );
    let cfg = layer_config(load);
    let mut cfg_nf = cfg.clone();
    cfg_nf.layers.truncate(2);
    let pts: Vec<(f64, f64)> = [
        (34.5, -12.0),
        (34.5, -6.0),
        (34.5, 0.0),
        (34.5, 3.0),
        (34.5, 5.0),
    ]
    .into_iter()
    .chain([20.0, 30.0, 40.0, 60.0, 100.0, 200.0].map(|f| (f, 0.0)))
    .collect();
    // Calibration frequency 34.5 Hz is not a multiple of 4: use 36 Hz.
    let pts: Vec<(f64, f64)> = pts
        .into_iter()
        .map(|(f, l)| (if f == 34.5 { 36.0 } else { f }, l))
        .collect();
    println!("\ncore contribution ({load:?}): H2, H3 dBc of the core alone; circuit | layer flux");
    let rows = par(pts.len(), |j| {
        let (f, l) = pts[j];
        let mut a = Model::Circuit(Box::new(sat.clone()));
        let mut b = Model::Circuit(Box::new(lin.clone()));
        let ta = measure(&mut a, RATE, f, l, 0.8);
        let tb = measure(&mut b, RATE, f, l, 0.8);
        let mut c = layer(&cfg, RATE);
        let mut d = layer(&cfg_nf, RATE);
        let tc = measure(&mut c, RATE, f, l, 0.8);
        let td = measure(&mut d, RATE, f, l, 0.8);
        let r = |x: &Tone, y: &Tone, k: usize| db(x.h[k].sub(y.h[k]).mag() / x.h[1].mag());
        format!(
            "{f:>5.0} Hz {l:+4.0} dBFS: circuit H2 {:6.1} H3 {:6.1} H5 {:6.1} | layer H2 {:6.1} H3 {:6.1} H5 {:6.1}   (circuit total THD {:6.1}, linear-core THD {:6.1})",
            r(&ta, &tb, 2),
            r(&ta, &tb, 3),
            r(&ta, &tb, 5),
            r(&tc, &td, 2),
            r(&tc, &td, 3),
            r(&tc, &td, 5),
            ta.thd_db(),
            tb.thd_db()
        )
    });
    for r in rows {
        println!("  {r}");
    }
}

/// Each stage alone: the driver's plate (circuit) against the driver layer
/// alone; the power stage from an ideal driver against the layers after
/// the driver (power triode, core, output stage).
fn section_stages() {
    let base = circuit(opts(Load::Resistive), RATE);
    let mut drv_cfg = layer_config(Load::Resistive);
    drv_cfg.layers.truncate(1);
    if let HarmonicsLayer::Chebyshev(driver) = &mut drv_cfg.layers[0] {
        driver.shared_supply = None;
    }
    drv_cfg.output_stage = None;
    let levels = [-12.0, 0.0, 5.0, 10.0];
    println!(
        "\ndriver alone, 1 kHz (circuit: its plate, AC; layer: se_triode_driver at its drive)"
    );
    let rows = par(levels.len() * 2, |j| {
        let l = levels[j / 2];
        let amp = 10f64.powf(l / 20.0);
        let (x, from) = tone(RATE, 1000.0, amp, 0.4);
        let y = if j % 2 == 0 {
            let mut a = base.clone();
            x.iter()
                .map(|&s| {
                    a.tick(s);
                    a.out[set_amp::O_VPD]
                })
                .collect()
        } else {
            layer(&drv_cfg, RATE).run(&x)
        };
        let t = Tone {
            h: phasors(&y, from, RATE, 1000.0),
        };
        format!(
            "{} {l:+4.0} dBFS {}",
            if j % 2 == 0 { "circ " } else { "layer" },
            harm_row(&t)
        )
    });
    for r in rows {
        println!("  {r}");
    }
    for load in [Load::Resistive, Load::Speaker] {
        let p = circuit(
            Options {
                ideal_driver: true,
                ..opts(load)
            },
            RATE,
        );
        let mut cfg = layer_config(load);
        cfg.layers.remove(0);
        let pts = [
            (20.0, 0.0),
            (40.0, 0.0),
            (100.0, 0.0),
            (100.0, -12.0),
            (1000.0, 0.0),
            (1000.0, -12.0),
        ];
        println!("\npower stage alone (ideal driver), {load:?}");
        let rows = par(pts.len() * 2, |j| {
            let (f, l) = pts[j / 2];
            let mut m = if j % 2 == 0 {
                Model::Circuit(Box::new(p.clone()))
            } else {
                layer(&cfg, RATE)
            };
            let t = measure(&mut m, RATE, f, l, 0.6);
            format!(
                "{} {f:>5.0} Hz {l:+4.0} dBFS {}",
                if j % 2 == 0 { "circ " } else { "layer" },
                harm_row(&t)
            )
        });
        for r in rows {
            println!("  {r}");
        }
    }
}

/// Calibrate the core's gap share: its own H3 at the flux layer's anchor
/// (36 Hz, rated power = +5 dBFS, 8 ohm) against the layer's.
fn section_calib() {
    let shares: Vec<(f64, f64)> = [0.25, 0.3]
        .iter()
        .flat_map(|&u| [0.5, 0.7, 0.8, 0.9, 0.95, 0.98].map(move |g| (u, g)))
        .collect();
    let lin = circuit(
        Options {
            gap_share: 1.0,
            ..opts(Load::Resistive)
        },
        RATE,
    );
    let rows = par(shares.len(), |i| {
        let sat = circuit(
            Options {
                u_dc: shares[i].0,
                gap_share: shares[i].1,
                ..opts(Load::Resistive)
            },
            RATE,
        );
        let mut s = format!("  u_dc {:.2} gap share {:.2}:", shares[i].0, shares[i].1);
        for (f, l) in [(36.0, 5.0), (36.0, 0.0), (20.0, 0.0)] {
            let mut a = Model::Circuit(Box::new(sat.clone()));
            let mut b = Model::Circuit(Box::new(lin.clone()));
            let ta = measure(&mut a, RATE, f, l, 0.8);
            let tb = measure(&mut b, RATE, f, l, 0.8);
            let r = |k: usize| db(ta.h[k].sub(tb.h[k]).mag() / ta.h[1].mag());
            let _ = write!(
                s,
                "  {f} Hz {l:+} dBFS core H2 {:6.1} H3 {:6.1}",
                r(2),
                r(3)
            );
        }
        s
    });
    println!("\ncore calibration (layer anchor: H3 -48.1 dBc at 36 Hz +5 dBFS)");
    for r in rows {
        println!("{r}");
    }
}

/// Lock-in envelope of the fundamental and H2, 10 ms frames.
fn envelope(y: &[f64], rate: f64, f: f64, frame_s: f64) -> Vec<(f64, f64)> {
    let n = (frame_s * rate) as usize;
    y.chunks(n)
        .filter(|c| c.len() == n)
        .enumerate()
        .map(|(i, c)| {
            let p = phasors(&[vec![0.0; 0], c.to_vec()].concat(), 0, rate, f);
            let _ = i;
            (p[1].mag(), p[2].mag() / p[1].mag().max(1e-30))
        })
        .collect()
}

fn section_burst() {
    // -20 dBFS 1 kHz, a 300 ms burst at +X dBFS, back to -20 dBFS. 10 ms
    // frames hold 10 whole cycles.
    let rate = 192_000.0;
    for (opt_name, opt) in [
        ("fixed bias, regulated", opts(Load::Resistive)),
        (
            "cathode bias, tube rectifier CLC",
            Options {
                bias: Bias::Cathode,
                supply: Supply::Rectified {
                    rectifier: Rectifier::Tube,
                    mains_hz: None,
                },
                ..opts(Load::Resistive)
            },
        ),
    ] {
        let base = circuit(opt, rate);
        let cfg = layer_config(Load::Resistive);
        for burst_db in [0.0, 6.0, 12.0] {
            let jobs = par(2, |j| {
                let (pre, on, post) = (0.3, 0.3, 0.6);
                let n = ((pre + on + post) * rate) as usize;
                let w = TAU * 1000.0 / rate;
                let lo = 0.1;
                let hi = 10f64.powf(burst_db / 20.0);
                let x: Vec<f64> = (0..n)
                    .map(|s| {
                        let t = s as f64 / rate;
                        let a = if t >= pre && t < pre + on { hi } else { lo };
                        a * (w * s as f64).cos()
                    })
                    .collect();
                if j == 0 {
                    let mut a = base.clone();
                    let mut y = Vec::with_capacity(n);
                    let mut grid = Vec::with_capacity(n);
                    let mut bp = Vec::with_capacity(n);
                    let mut vk = Vec::with_capacity(n);
                    for &s in &x {
                        y.push(a.tick(s));
                        grid.push(a.out[set_amp::O_VGK]);
                        bp.push(a.out[set_amp::O_BPLUS]);
                        vk.push(a.out[set_amp::O_VK]);
                    }
                    (y, Some((grid, bp, vk)))
                } else {
                    let mut m = layer(&cfg, rate);
                    (m.run(&x), None)
                }
            });
            println!("\nburst +{burst_db} dBFS (300 ms) on -20 dBFS, 1 kHz, {opt_name}");
            for (j, (y, extra)) in jobs.iter().enumerate() {
                let env = envelope(y, rate, 1000.0, 0.01);
                let rest = env[25].0;
                let mut s = String::new();
                let marks = [
                    28usize, 31, 35, 45, 58, 59, 60, 61, 63, 66, 70, 80, 90, 105, 119,
                ];
                for &m in &marks {
                    if m < env.len() {
                        let (a, h2) = env[m];
                        let rel = if (30..60).contains(&m) {
                            db(a / (rest * 10f64.powf(burst_db / 20.0) / 0.1))
                        } else {
                            db(a / rest)
                        };
                        let _ = write!(s, " t{}ms {:+.2}dB/H2 {:.1}", m * 10, rel, db(h2));
                    }
                }
                println!("  {} {s}", if j == 0 { "circ " } else { "layer" });
                if let Some((grid, bp, vk)) = extra {
                    // Grid DC (mean per 10 ms frame) and B+ around the burst.
                    let fr = (0.01 * rate) as usize;
                    let mean = |v: &Vec<f64>, i: usize| {
                        v[i * fr..(i + 1) * fr].iter().sum::<f64>() / fr as f64
                    };
                    let mut s = String::from("        grid DC V:");
                    for &m in &marks {
                        if (m + 1) * fr <= grid.len() {
                            let _ = write!(s, " {:.1}", mean(grid, m));
                        }
                    }
                    println!("{s}");
                    let mut s = String::from("        B+ V:");
                    for &m in &marks {
                        if (m + 1) * fr <= bp.len() {
                            let _ = write!(s, " {:.2}", mean(bp, m));
                        }
                    }
                    println!("{s}");
                    if opt.bias == Bias::Cathode {
                        let mut s = String::from("        cathode V:");
                        for &m in &marks {
                            if (m + 1) * fr <= vk.len() {
                                let _ = write!(s, " {:.2}", mean(vk, m));
                            }
                        }
                        println!("{s}");
                    }
                    let mx = grid.iter().cloned().fold(f64::MIN, f64::max);
                    println!("        grid peak {mx:+.1} V (Vgk)");
                }
            }
        }
    }
}

fn section_imd() {
    let rate = RATE;
    for load in [Load::Resistive, Load::Speaker] {
        let base = circuit(opts(load), rate);
        let cfg = layer_config(load);
        for peak_db in [-12.0, 0.0] {
            let rows = par(4, |j| {
                let smpte = j / 2 == 0;
                let peak = 10f64.powf(peak_db / 20.0);
                let ns = (0.6 * rate) as usize;
                let nw = (WINDOW_S * rate) as usize;
                let fade = (0.03 * rate) as usize;
                let (f1, f2, a1, a2) = if smpte {
                    (60.0, 7000.0, 0.8 * peak, 0.2 * peak)
                } else {
                    (19000.0, 20000.0, 0.5 * peak, 0.5 * peak)
                };
                let x: Vec<f64> = (0..ns + nw)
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
                let mut m = if j % 2 == 0 {
                    Model::Circuit(Box::new(base.clone()))
                } else {
                    layer(&cfg, rate)
                };
                let y = m.run(&x);
                // Lines on a 4 Hz grid: phasor at any frequency.
                let at = |f: f64| phasors(&y, ns, rate, f)[1].mag();
                if smpte {
                    let c = at(f2);
                    let side: f64 = (1..=3)
                        .map(|n| at(f2 - n as f64 * f1).powi(2) + at(f2 + n as f64 * f1).powi(2))
                        .sum();
                    format!(
                        "SMPTE 60+7k 4:1 IMD {:6.1} dB",
                        10.0 * (side / (c * c)).log10()
                    )
                } else {
                    let c = at(f2);
                    let d2 = at(f2 - f1);
                    let d3 = at(2.0 * f1 - f2).hypot(at(2.0 * f2 - f1));
                    format!(
                        "CCIF 19+20k d2 (1k) {:6.1} d3 (18k,21k) {:6.1} dB",
                        db(d2 / c),
                        db(d3 / c)
                    )
                }
            });
            println!(
                "\nIMD {load:?} at {peak_db} dBFS peak: circ {} | layer {}   ;   circ {} | layer {}",
                rows[0], rows[1], rows[2], rows[3]
            );
        }
    }
}

fn section_clip() {
    let levels = [0.0, 3.0, 5.0, 6.0, 7.0, 8.0, 10.0, 12.0, 15.0, 20.0];
    let base = circuit(opts(Load::Resistive), RATE);
    let cfg = layer_config(Load::Resistive);
    println!("\nclipping, 1 kHz, 8 ohm: gain re small signal, H2, H3, THD; grid peak");
    let rows = par(levels.len() * 2, |j| {
        let l = levels[j / 2];
        if j % 2 == 0 {
            let mut a = base.clone();
            let amp = 10f64.powf(l / 20.0);
            let (x, from) = tone(RATE, 1000.0, amp, 0.4);
            let mut y = Vec::with_capacity(x.len());
            let mut gmax = f64::MIN;
            let mut ypk = 0.0f64;
            for (i, &s) in x.iter().enumerate() {
                let v = a.tick(s);
                y.push(v);
                if i >= from {
                    gmax = gmax.max(a.out[set_amp::O_VGK]);
                    ypk = ypk.max(v.abs());
                }
            }
            let t = Tone {
                h: phasors(&y, from, RATE, 1000.0),
            };
            format!(
                "circ  {l:>4.0} dBFS gain {:+6.2} H2 {:6.1} H3 {:6.1} THD {:6.1}  grid peak {:+6.1} V  out peak {:.3}",
                t.fund_db(amp),
                t.dbc(2),
                t.dbc(3),
                t.thd_db(),
                gmax,
                ypk
            )
        } else {
            let mut m = layer(&cfg, RATE);
            let amp = 10f64.powf(l / 20.0);
            let (x, from) = tone(RATE, 1000.0, amp, 0.4);
            let y = m.run(&x);
            let ypk = y[from..].iter().fold(0.0f64, |a, &b| a.max(b.abs()));
            let t = Tone {
                h: phasors(&y, from, RATE, 1000.0),
            };
            format!(
                "layer {l:>4.0} dBFS gain {:+6.2} H2 {:6.1} H3 {:6.1} THD {:6.1}  out peak {:.3}",
                t.fund_db(amp),
                t.dbc(2),
                t.dbc(3),
                t.thd_db(),
                ypk
            )
        }
    });
    for r in rows {
        println!("  {r}");
    }
}

fn section_follow() {
    // Reference -20 dB; the volume -40..0 dB. Input -12 dBFS, 1 kHz and 40 Hz.
    let reference = -20.0;
    let vols = [-40.0, -30.0, -20.0, -15.0, -10.0, -5.0, 0.0];
    let base = circuit(opts(Load::Speaker), RATE);
    println!("\ndrive follow (reference {reference} dB), input -12 dBFS, speaker load");
    for f in [1000.0, 40.0] {
        let rows = par(vols.len() * 2, |j| {
            let vol = vols[j / 2];
            let o = vol - reference;
            let g = 10f64.powf(o / 20.0);
            if j % 2 == 0 {
                // The volume before the amp: the input scaled by the offset,
                // the output by its inverse (the same small-signal gain).
                let mut a = base.clone();
                let amp = 10f64.powf(-12.0 / 20.0);
                let (x, from) = tone(RATE, f, amp * g, 0.6);
                let y: Vec<f64> = x.iter().map(|&s| a.tick(s) / g).collect();
                let t = Tone {
                    h: phasors(&y, from, RATE, f),
                };
                format!("circ  vol {vol:>4.0}: {}", harm_row(&t))
            } else {
                let mut cfg = layer_config(Load::Speaker);
                cfg.drive_follows_volume = Some(DriveFollow {
                    volume_db: Some(vol),
                    ..DriveFollow::new(reference)
                });
                let mut h = Harmonics::try_analysis(&cfg, RATE, 1).expect("follow");
                h.set_master_volume_db(vol);
                let mut m = Model::Layer(Box::new(h));
                let t = measure(&mut m, RATE, f, -12.0, 0.6);
                format!("layer vol {vol:>4.0}: {}", harm_row(&t))
            }
        });
        println!("  {f} Hz:");
        for r in rows {
            println!("    {r}");
        }
    }
}

fn section_supply() {
    let variants: Vec<(&str, Options)> = vec![
        ("regulated, fixed bias", opts(Load::Speaker)),
        (
            "tube rectifier CLC (avg), fixed",
            Options {
                supply: Supply::Rectified {
                    rectifier: Rectifier::Tube,
                    mains_hz: None,
                },
                ..opts(Load::Speaker)
            },
        ),
        (
            "silicon CLC (avg), fixed",
            Options {
                supply: Supply::Rectified {
                    rectifier: Rectifier::Silicon,
                    mains_hz: None,
                },
                ..opts(Load::Speaker)
            },
        ),
        (
            "regulated, cathode bias",
            Options {
                bias: Bias::Cathode,
                ..opts(Load::Speaker)
            },
        ),
        (
            "tube CLC, cathode bias",
            Options {
                bias: Bias::Cathode,
                supply: Supply::Rectified {
                    rectifier: Rectifier::Tube,
                    mains_hz: None,
                },
                ..opts(Load::Speaker)
            },
        ),
        (
            "no grid current",
            Options {
                grid_current: false,
                ..opts(Load::Speaker)
            },
        ),
    ];
    let rate = 192_000.0;
    println!("\nsupply and bias variants (speaker): 1 kHz and 40 Hz at 0 and +6 dBFS");
    let pts = [(1000.0, 0.0), (1000.0, 6.0), (40.0, 0.0), (40.0, 6.0)];
    let bases: Vec<Amp> = par(variants.len(), |i| circuit(variants[i].1, rate));
    let rows = par(variants.len() * pts.len(), |j| {
        let (v, p) = (j / pts.len(), j % pts.len());
        let (f, l) = pts[p];
        let mut a = bases[v].clone();
        let amp = 10f64.powf(l / 20.0);
        let (x, from) = tone(rate, f, amp, 1.5);
        let mut y = Vec::with_capacity(x.len());
        let mut bp = (f64::MAX, 0.0f64, 0.0f64);
        for (i, &s) in x.iter().enumerate() {
            y.push(a.tick(s));
            if i == 0 {
                bp.2 = a.out[set_amp::O_BPLUS];
            }
            if i >= from {
                bp.0 = bp.0.min(a.out[set_amp::O_BPLUS]);
                bp.1 = bp.1.max(a.out[set_amp::O_BPLUS]);
            }
        }
        let t = Tone {
            h: phasors(&y, from, rate, f),
        };
        format!(
            "{:<34} {f:>5.0} Hz {l:+3.0}: gain {:+5.2} H2 {:6.1} H3 {:6.1} THD {:6.1}  B+ {:.1} -> {:.1}..{:.1}",
            variants[v].0,
            t.fund_db(amp),
            t.dbc(2),
            t.dbc(3),
            t.thd_db(),
            bp.2,
            bp.0,
            bp.1
        )
    });
    for r in rows {
        println!("  {r}");
    }
    // Mains hum: full-wave from the mains through the tube rectifier.
    let opt = Options {
        supply: Supply::Rectified {
            rectifier: Rectifier::Tube,
            mains_hz: Some(50.0),
        },
        ..opts(Load::Speaker)
    };
    let mut a = circuit(opt, rate);
    // The AC source's peak, tuned so the settled B+ meets the averaged one.
    let target = a.vals.bplus;
    let mut peak = a.vals.e_src * 1.05;
    for _ in 0..4 {
        a.vals.e_src = peak;
        let mut s = 0.0;
        let n = (1.0 * rate) as usize;
        for i in 0..(3.0 * rate) as usize {
            a.tick(0.0);
            if i >= (2.0 * rate) as usize && i < (2.0 * rate) as usize + n {
                s += a.out[set_amp::O_BPLUS];
            }
        }
        let mean = s / n as f64;
        peak += target - mean;
    }
    a.vals.e_src = peak;
    let (x, from) = tone(rate, 1000.0, 0.0, 2.0);
    let y: Vec<f64> = x.iter().map(|&s| a.tick(s)).collect();
    let h = phasors(&y, from, rate, 100.0);
    println!(
        "  mains 50 Hz full wave, tube rectifier: hum at the output, 100 Hz {:.1} dBFS, 200 Hz {:.1}, 300 Hz {:.1} (re 0 dBFS = 2 W peak; source peak {:.0} V)",
        db(h[1].mag()),
        db(h[2].mag()),
        db(h[3].mag()),
        peak
    );
}

/// Rates and oversampling: response and in-band aliasing of the circuit run
/// at each solver rate, against the reference at 768 kHz.
fn section_rates() {
    let rates = [44_100.0, 88_200.0, 176_400.0, 352_800.0, 768_000.0];
    println!(
        "\nsolver rate: small-signal response at 10k/20k (dB re 1k), and a 0/+6 dBFS 10 kHz tone's in-band non-harmonic energy (dBc)"
    );
    let rows = par(rates.len(), |i| {
        let r = rates[i];
        let base = circuit(opts(Load::Speaker), r);
        let mut s = format!("  {:>6.1} kHz:", r / 1000.0);
        for f in [10000.0, 20000.0] {
            let mut m = Model::Circuit(Box::new(base.clone()));
            let t = measure(&mut m, r, f, -40.0, 0.3);
            let _ = write!(s, " {f:.0}: {:+.2} dB", t.fund_db(0.01));
        }
        for l in [0.0, 6.0] {
            let mut m = Model::Circuit(Box::new(base.clone()));
            let amp = 10f64.powf(l / 20.0);
            let (x, from) = tone(r, 10000.0, amp, 0.3);
            let y = m.run(&x);
            // Total in-band (< 20 kHz) energy minus DC and harmonics.
            let seg = &y[from..];
            let n = seg.len();
            let mut plan = rustfft::FftPlanner::<f64>::new();
            let fft = plan.plan_fft_forward(n);
            let mut buf: Vec<audivane_dsp_core::Complex64> = seg
                .iter()
                .map(|&v| audivane_dsp_core::Complex64::new(v, 0.0))
                .collect();
            fft.process(&mut buf);
            let df = r / n as f64;
            let mut fund = 0.0;
            let mut other = 0.0;
            for (b, c) in buf.iter().enumerate().take(n / 2) {
                let f = b as f64 * df;
                let p = c.norm_sqr();
                if (f - 10000.0).abs() < 0.5 * df {
                    fund += p;
                } else if f > 1.0 && f < 20000.0 {
                    other += p;
                }
            }
            let _ = write!(
                s,
                "  {l:+.0} dBFS alias {:6.1} dBc",
                10.0 * (other / fund).log10()
            );
        }
        s
    });
    for r in rows {
        println!("{r}");
    }
}

fn section_cost() {
    // Music-like: three tones and noise, -12 dBFS RMS-ish, 2 s.
    println!("\ncost per channel (one core), music-like input at about -6 dBFS peak:");
    let rates: [(f64, &str); 6] = [
        (176_400.0, "44.1k x4"),
        (88_200.0, "44.1k x2"),
        (192_000.0, "96k x2"),
        (96_000.0, "96k x1"),
        (384_000.0, "384k x1"),
        (768_000.0, "768k x1"),
    ];
    for (rate, name) in rates {
        for load in [Load::Resistive, Load::Speaker] {
            let mut a = circuit(opts(load), rate);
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
            // Best of five (the machine is shared): each run from the
            // same settled state.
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
            let _ = &mut a;
            // The layer model on the same input at the output rate.
            let out_rate = match name {
                "44.1k x4" | "44.1k x2" => 44_100.0,
                "96k x2" | "96k x1" => 96_000.0,
                _ => rate,
            };
            let cfg = layer_config(load);
            let mut h = Harmonics::try_analysis(&cfg, out_rate, 1).expect("layer");
            let nl = (0.5 * out_rate) as usize;
            let mut y: Vec<f64> = x
                .iter()
                .step_by((rate / out_rate) as usize)
                .copied()
                .take(nl)
                .collect();
            let mut el_l = f64::MAX;
            for _ in 0..5 {
                let mut yy = y.clone();
                let mut hh = h.clone();
                let t1 = std::time::Instant::now();
                for c in yy.chunks_mut(512) {
                    hh.process(&mut [c]);
                }
                el_l = el_l.min(t1.elapsed().as_secs_f64());
            }
            let _ = &mut h;
            let _ = &mut y;
            println!(
                "  {name:<9} ({:>6.1} kHz) {load:?}: {:6.1} ns/sample, {:.3} s per audio s ({:.1}% of a core), Newton {:.2} it/sample (max {}, failures {}) | layer at {:.1} kHz {:.4} s per audio s  [{acc:.1e}]",
                rate / 1000.0,
                el / n as f64 * 1e9,
                el / 0.5,
                el / 0.5 * 100.0,
                st.iterations as f64 / st.samples as f64,
                st.max_iterations,
                st.failures,
                out_rate / 1000.0,
                el_l / 0.5,
            );
        }
    }
    println!("  cores: {}", threads());
}

fn dev_eval(
    d: &set_amp::Devices,
    ctx: dk::StepCtx,
    v: &[f64],
    i: &mut [f64],
    jac: &mut [[f64; dk::MAXK]; dk::MAXK],
) {
    use dk::Nonlinear;
    d.eval(ctx, v, i, jac);
}

/// Per-call cost of the pieces of a Newton iteration.
fn section_micro() {
    use std::hint::black_box;
    let t = set_amp::POWER_TRIODE;
    let n = 20_000_000;
    let t0 = std::time::Instant::now();
    let mut acc = 0.0;
    for i in 0..n {
        let vg = -73.0 + (i % 1000) as f64 * 0.05;
        let (a, b, c) = t.ip(black_box(vg), black_box(350.0 - (i % 777) as f64 * 0.1));
        acc += a + b + c;
    }
    let koren = t0.elapsed().as_secs_f64() / n as f64 * 1e9;
    let t0 = std::time::Instant::now();
    for i in 0..n {
        let x = black_box(1.0 + (i % 1000) as f64 * 0.01);
        acc += x.powf(0.5);
    }
    let powf = t0.elapsed().as_secs_f64() / n as f64 * 1e9;
    let t0 = std::time::Instant::now();
    for i in 0..n {
        let x = black_box(-1.0 - (i % 1000) as f64 * 0.01);
        acc += x.exp();
    }
    let exp = t0.elapsed().as_secs_f64() / n as f64 * 1e9;
    let t0 = std::time::Instant::now();
    for i in 0..n {
        let x = black_box(1.0 + (i % 1000) as f64 * 0.01);
        acc += x.ln_1p();
    }
    let ln1p = t0.elapsed().as_secs_f64() / n as f64 * 1e9;
    // The whole device evaluation at a typical point.
    let a = circuit(opts(Load::Resistive), 96_000.0);
    let dev = a.dev.clone();
    let ctx = a.dk.ctx;
    let mut v = [0.0; 8];
    v[..5].copy_from_slice(&[-6.0, 200.0, -73.0, 350.0, 0.0]);
    let mut i = [0.0; 8];
    let mut jac = [[0.0; dk::MAXK]; dk::MAXK];
    let t0 = std::time::Instant::now();
    for s in 0..n {
        v[2] = -73.0 + (s % 1000) as f64 * 0.05;
        dev_eval(&dev, ctx, black_box(&v[..5]), &mut i[..5], &mut jac);
        acc += i[3];
    }
    let devs = t0.elapsed().as_secs_f64() / n as f64 * 1e9;
    let mut step = a.clone();
    let m = 2_000_000;
    let t0 = std::time::Instant::now();
    for s in 0..m {
        acc += step.tick(black_box(0.3 * (s as f64 * 0.01).sin()));
    }
    let tick = t0.elapsed().as_secs_f64() / m as f64 * 1e9;
    let st = step.dk.stats;
    println!(
        "micro: device eval {devs:.1} ns, whole sample {tick:.1} ns at {:.2} iterations; cycles/sample pre {:.0} newton {:.0} post {:.0}",
        st.iterations as f64 / st.samples as f64,
        st.cyc[0] as f64 / st.samples as f64,
        st.cyc[1] as f64 / st.samples as f64,
        st.cyc[2] as f64 / st.samples as f64
    );
    // The same solver with a linear stand-in for the devices: the cost of
    // the algebra alone.
    struct Stub;
    impl dk::Nonlinear for Stub {
        fn eval(
            &self,
            _: dk::StepCtx,
            v: &[f64],
            i: &mut [f64],
            jac: &mut [[f64; dk::MAXK]; dk::MAXK],
        ) {
            for q in 0..v.len() {
                i[q] = 1e-4 * v[q] + 1e-9 * v[q] * v[q];
                jac[q][q] = 1e-4 + 2e-9 * v[q];
            }
        }
        fn commit(&mut self, _: dk::StepCtx, _: &[f64]) {}
    }
    let b = set_amp::build(&opts(Load::Resistive));
    let mut d = dk::Dk::new(&b.net, 1.0 / 96_000.0, dk::Integrator::Trapezoidal);
    let mut u = vec![0.0; b.nu];
    let mut out = [0.0; 8];
    let mut stub = Stub;
    for s in 0..m {
        u[b.u_in] = 0.3 * (s as f64 * 0.01).sin();
        d.step(black_box(&u), &mut stub, &mut out);
        acc += out[0];
    }
    let st = d.stats;
    println!(
        "micro: linear stand-in: {:.2} iterations; cycles/sample pre {:.0} newton {:.0} post {:.0}",
        st.iterations as f64 / st.samples as f64,
        st.cyc[0] as f64 / st.samples as f64,
        st.cyc[1] as f64 / st.samples as f64,
        st.cyc[2] as f64 / st.samples as f64
    );
    println!(
        "\nmicro: Koren ip {koren:.1} ns, powf {powf:.1} ns, exp {exp:.1} ns, ln_1p {ln1p:.1} ns  [{acc:.1e}]"
    );
}

/// An input signal by sample index.
type Probe = Box<dyn Fn(usize) -> f64 + Sync>;

fn section_robust() {
    let rate = 192_000.0;
    let base = circuit(opts(Load::Speaker), rate);
    println!("\nrobustness (speaker, 192 kHz): extreme inputs");
    let cases: Vec<(&str, Probe)> = vec![
        (
            "20 Hz square +40 dBFS",
            Box::new(|s| if (s / 4800) % 2 == 0 { 100.0 } else { -100.0 }),
        ),
        (
            "white noise +20 dBFS",
            Box::new(|s| {
                let mut z = (s as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                z ^= z >> 31;
                ((z >> 11) as f64 / (1u64 << 53) as f64 - 0.5) * 20.0
            }),
        ),
        ("DC step +1", Box::new(|_| 1.0)),
        ("DC step +100", Box::new(|_| 100.0)),
        (
            "Nyquist +1",
            Box::new(|s| if s % 2 == 0 { 1.0 } else { -1.0 }),
        ),
        (
            "NaN burst in a 1k tone",
            Box::new(|s| {
                if (1000..1100).contains(&s) {
                    f64::NAN
                } else {
                    (TAU * 1000.0 * s as f64 / 192_000.0).sin()
                }
            }),
        ),
        (
            "Inf burst",
            Box::new(|s| {
                if (1000..1010).contains(&s) {
                    f64::INFINITY
                } else {
                    0.0
                }
            }),
        ),
        (
            "1e300 impulse",
            Box::new(|s| if s == 1000 { 1e300 } else { 0.0 }),
        ),
    ];
    let rows = par(cases.len(), |i| {
        let (name, f) = &cases[i];
        let mut a = base.clone();
        a.dk.stats = Default::default();
        let n = (1.0 * rate) as usize;
        let mut peak = 0.0f64;
        let mut finite = true;
        let mut after = 0.0f64;
        for s in 0..n {
            let y = a.tick(f(s));
            finite &= y.is_finite();
            peak = peak.max(y.abs());
        }
        // Recovery: 1 s of silence, then a -20 dBFS tone should read right.
        for _ in 0..n {
            a.tick(0.0);
        }
        let mut m = Model::Circuit(Box::new(a.clone()));
        let t = measure(&mut m, rate, 1000.0, -20.0, 0.2);
        after = after.max(t.fund_db(0.1));
        let st = a.dk.stats;
        format!(
            "{name:<24} finite {finite}, out peak {peak:8.3}, Newton max {} it, failures {}, sanitized {}, then -20 dBFS gain {:+.2} dB H2 {:.1}",
            st.max_iterations,
            st.failures,
            st.sanitized,
            after,
            t.dbc(2)
        )
    });
    for r in rows {
        println!("  {r}");
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let all = args.is_empty();
    let on = |s: &str| all || args.iter().any(|a| a == s);
    let t = std::time::Instant::now();
    let sections: [(&str, fn()); 15] = [
        ("micro", section_micro),
        ("op", section_op),
        ("stages", section_stages),
        ("calib", section_calib),
        ("level", section_level),
        ("freq", section_freq),
        ("core", section_core),
        ("burst", section_burst),
        ("imd", section_imd),
        ("clip", section_clip),
        ("follow", section_follow),
        ("supply", section_supply),
        ("rates", section_rates),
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

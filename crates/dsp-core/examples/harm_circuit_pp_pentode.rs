//! Compare the push-pull pentode circuit with the production layers.
//! Run in release mode. Optional sections: response, sweep, burst, imd,
//! core, sag, variants, robust, stress, cost. With no arguments, run every section.
#[path = "harm_circuit_pp_pentode/circuit.rs"]
mod circuit;
#[path = "harm_circuit_study/dk.rs"]
mod dk;
#[path = "harm_circuit_pp_pentode/supply.rs"]
mod supply;

#[path = "../tests/common/harmonics_reference.rs"]
mod reference;

use audivane_dsp_core::Stage;
use audivane_dsp_core::harmonics::Harmonics;
use audivane_dsp_core::harmonics::HarmonicsAnalysisConfig;
use audivane_dsp_core::output_stage::Response;
use audivane_protocol::{ImpedanceCurve, ImpedancePoint, LoadRef};
use circuit::{Amp, Bias, Elements, Halves, Load, Options, Splitter};
use reference::fitted_system;
use std::f64::consts::{PI, TAU};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;
use supply::{InputFilter, Rectifier, SupplyKind};

const RATE: f64 = 384_000.0;
const LOADS: [Load; 2] = [Load::Resistive, Load::Speaker];
const WINDOW: f64 = 0.2;
const REF: f64 = 1_000.0;

fn db(x: f64) -> f64 {
    20.0 * x.abs().max(1e-15).log10()
}

fn amplitude(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

fn config(opt: Options) -> HarmonicsAnalysisConfig {
    let mut cfg = if opt.supply == Options::tube_rectifier().supply {
        fitted_system("pp_amp_tube_rectifier")
    } else {
        fitted_system("pp_amp")
    };
    if opt.load == Load::Resistive {
        cfg.output_stage.as_mut().unwrap().load = Some(LoadRef::Curve(ImpedanceCurve {
            name: "8 ohm resistor".into(),
            points: [10.0, REF, 100_000.0]
                .map(|hz| ImpedancePoint {
                    hz,
                    ohm: 8.0,
                    deg: Some(0.0),
                })
                .to_vec(),
        }));
    }
    cfg
}

fn layer_config(opt: Options, x: &[f64]) -> Vec<f64> {
    let mut stage = Harmonics::try_analysis(&config(opt), RATE, 1).unwrap();
    let mut y = x.to_vec();
    for block in y.chunks_mut(512) {
        stage.process(&mut [block]);
    }
    y
}

fn parallel<T: Send>(n: usize, job: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let threads = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(n);
    let cursor = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut local = Vec::new();
                    loop {
                        let j = cursor.fetch_add(1, Ordering::Relaxed);
                        if j >= n {
                            break;
                        }
                        local.push((j, job(j)));
                    }
                    local
                })
            })
            .collect();
        let mut results: Vec<_> = handles
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect();
        results.sort_unstable_by_key(|(i, _)| *i);
        results.into_iter().map(|(_, result)| result).collect()
    })
}

fn signal(rate: f64, settle: f64, source: impl Fn(f64) -> f64) -> (Vec<f64>, usize) {
    let n = (rate * settle).round() as usize;
    let x = (0..n + (rate * WINDOW).round() as usize)
        .map(|i| {
            let t = i as f64 / rate;
            let fade = 0.5 - 0.5 * (PI * (t / 0.025).min(1.0)).cos();
            fade * source(t)
        })
        .collect();
    (x, n)
}

fn line(y: &[f64], rate: f64, f: f64) -> (f64, f64) {
    let (si, co) = (TAU * f / rate).sin_cos();
    let (mut s, mut c) = (0.0, 1.0);
    let (mut re, mut im) = (0.0, 0.0);
    for &x in y {
        re += x * c;
        im += x * s;
        (s, c) = (s * co + c * si, c * co - s * si);
    }
    let scale = 2.0 / y.len() as f64;
    (scale * re, scale * im)
}

fn mag(y: &[f64], rate: f64, f: f64) -> f64 {
    let (re, im) = line(y, rate, f);
    re.hypot(im)
}

fn spectrum(y: &[f64], rate: f64, f: f64, input_db: f64) -> String {
    let f1 = mag(y, rate, f);
    let levels = (2..=9)
        .map(|h| format!("{:6.1}", db(mag(y, rate, f * h as f64) / f1)))
        .collect::<Vec<_>>()
        .join(" ");
    let peak = y.iter().map(|v| v.abs()).fold(0.0, f64::max);
    format!("{:+6.2} {:5.2} {levels}", db(f1) - input_db, peak)
}

/// Source impedance at 1 kHz (secondary, ohms) of an amp on the 8 ohm
/// bench: a test current at the output, V/I gives Zout || 8 ohms.
fn zout(amp: &Amp) -> f64 {
    let mut probe = amp.clone();
    let (test, n) = signal(probe.rate, 0.2, |t| 0.01 * (TAU * REF * t).sin());
    let y: Vec<_> = test.iter().map(|&i| probe.step_with_load(0.0, i)).collect();
    let (c, sn) = line(&y[n..], probe.rate, REF);
    let zr = -sn * 16.0 / 0.01;
    let zi = -c * 16.0 / 0.01;
    8.0 * zr.hypot(zi) / (8.0 - zr).hypot(zi)
}

fn response(amps: &[Amp; 4], options: &[Options; 4]) {
    let bare = Response::new(config(options[0]).output_stage.as_ref().unwrap()).unwrap();
    let norm = bare.raw(REF).norm();
    let source = zout(&amps[0]);
    println!("closed-loop source impedance at 1 kHz: {source:.3} ohm");

    let freqs = [
        10., 12., 16., 20., 30., 40., 50., 65., 80., 100., 150., 250., 500., 1_000., 2_000.,
        3_500., 5_000., 7_000., 10_000., 12_000., 15_000., 18_000., 20_000.,
    ];
    for (amp, &opt) in amps.iter().zip(options) {
        let target = Response::new(config(opt).output_stage.as_ref().unwrap()).unwrap();
        // The same layer stage at the circuit's own source impedance.
        let mut matched = config(opt).output_stage.unwrap();
        matched.source_ohm = source;
        let matched = Response::new(&matched).unwrap();
        let matched_norm = {
            let mut stage = config(options[0]).output_stage.unwrap();
            stage.source_ohm = source;
            Response::new(&stage).unwrap().raw(REF).norm()
        };
        let mut plus = amp.clone();
        let mut minus = amp.clone();
        let x = 0.001;
        let impulse: Vec<_> = (0..(0.5 * RATE) as usize)
            .map(|i| {
                let s = if i == 0 { x } else { 0.0 };
                (plus.step(s) - minus.step(-s)) / (2.0 * x)
            })
            .collect();
        let rows = parallel(freqs.len(), |j| {
            let f = freqs[j];
            let (r, i) = line(&impulse, RATE, f);
            let circ = db(r.hypot(i) * impulse.len() as f64 * 0.5);
            let layer = db(target.raw(f).norm() / norm);
            let same = db(matched.raw(f).norm() / matched_norm);
            (f, circ, layer, same)
        });
        let err = |k: usize| {
            rows.iter()
                .map(|r| (r.1 - [r.2, r.3][k]).abs())
                .fold(0.0, f64::max)
        };
        println!(
            "response {:?} {:?}: max error {:.3} dB against the layer at {source:.2} ohm, {:.3} dB against pp_amp (0.8 ohm); Hz circuit, layer at {source:.2} ohm, delta, pp_amp, delta",
            opt.load,
            opt.supply,
            err(1),
            err(0)
        );
        for (f, a, b, c) in rows {
            println!(
                "{f:6.0} {a:+.3} {c:+.3} {:+.3} {b:+.3} {:+.3}",
                a - c,
                a - b
            );
        }
    }
}

fn sweep(amps: &[Amp; 4], options: &[Options; 4]) {
    let points = [
        (1000., -30.),
        (1000., -24.),
        (1000., -18.),
        (1000., -12.),
        (1000., -6.),
        (1000., -3.),
        (1000., 0.),
        (1000., 2.),
        (1000., 4.),
        (1000., 6.),
        (1000., 9.),
        (1000., 12.),
        (20., 0.),
        (40., 0.),
        (80., 0.),
        (250., 0.),
        (2500., 0.),
        (5000., 0.),
        (7500., 0.),
        (10000., 0.),
        (20., -20.),
        (40., -20.),
        (10000., -20.),
    ];
    let rows = parallel(amps.len() * points.len(), |i| {
        let j = i / points.len();
        let (f, l) = points[i % points.len()];
        let opt = options[j];
        let mut amp = amps[j].clone();
        let a = amplitude(l);
        let (x, n) = signal(RATE, 0.40, |t| a * (TAU * f * t).sin());
        let mut rail = 0.0;
        let mut screen = 0.0;
        let mut grid_max = -100.0f64;
        let mut plate_min = 1000.0f64;
        let y: Vec<_> = x
            .iter()
            .enumerate()
            .map(|(k, &x)| {
                let y = amp.step(x);
                if k >= n {
                    let o = amp.observed();
                    rail += o.rail;
                    screen += (o.screen[0] + o.screen[1]) * 0.5;
                    grid_max = grid_max.max(o.grid[0]).max(o.grid[1]);
                    plate_min = plate_min.min(o.plate[0]).min(o.plate[1]);
                }
                y
            })
            .collect();
        let z = layer_config(opt, &x);
        let size = (x.len() - n) as f64;
        assert_eq!(amp.held, 0, "{opt:?}, {f} Hz {l} dBFS");
        format!(
            "{j} {f:5.0} {l:+4.0}  {}  |  {}  | {:6.1} {:6.1} {grid_max:+6.1} {plate_min:6.1}",
            spectrum(&y[n..], RATE, f, l),
            spectrum(&z[n..], RATE, f, l),
            rail / size,
            screen / size
        )
    });
    println!(
        "sweep: fixture Hz input dBFS, CIRCUIT and LAYER gain dB peak H2..H9 dBc, circuit mean B+ and Vscreen, max Vgrid, min Vplate"
    );
    for row in rows {
        println!("{row}");
    }
}

fn burst(amps: &[Amp; 4], options: &[Options; 4]) {
    let levels = [0.0, 6.0, 12.0];
    let rows = parallel(amps.len() * levels.len(), |i| {
        let j = i / levels.len();
        let level = levels[i % levels.len()];
        let mut amp = amps[j].clone();
        let a = amplitude(level);
        let frame = (RATE * 0.01) as usize;
        let x: Vec<_> = (0..100 * frame)
            .map(|s| {
                let l = if (20..50).contains(&(s / frame)) {
                    a
                } else {
                    0.1
                };
                l * (TAU * REF * s as f64 / RATE).sin()
            })
            .collect();
        let mut means = [[0.0; 3]; 100];
        let y: Vec<_> = x
            .iter()
            .enumerate()
            .map(|(s, &v)| {
                let y = amp.step(v);
                let o = amp.observed();
                let m = &mut means[s / frame];
                m[0] += o.rail / frame as f64;
                m[1] += (o.screen[0] + o.screen[1]) / (2 * frame) as f64;
                m[2] += (o.grid[0] + o.grid[1]) / (2 * frame) as f64;
                y
            })
            .collect();
        let z = layer_config(options[j], &x);
        let at = |y: &[f64], k| mag(&y[k * frame..(k + 1) * frame], RATE, REF);
        let baseline = [at(&y, 19), at(&z, 19)];
        let out: Vec<_> = [19, 20, 24, 39, 49, 50, 52, 55, 59, 69, 89]
            .into_iter()
            .map(|k| {
                let norm = if (20..50).contains(&k) { a / 0.1 } else { 1.0 };
                format!(
                    "{:4} {:+6.2} {:+6.2} {:6.1} {:6.1} {:+6.1}",
                    10 * k as i32 - 500,
                    db(at(&y, k) / (norm * baseline[0])),
                    db(at(&z, k) / (norm * baseline[1])),
                    means[k][0],
                    means[k][1],
                    means[k][2]
                )
            })
            .collect();
        assert_eq!(amp.held, 0);
        format!(
            "burst fixture {j}, {level:+.0} dBFS: ms from burst end, gain circuit/layer, B+ screen mean grid DC\n{}",
            out.join("\n")
        )
    });
    for row in rows {
        println!("{row}");
    }
}

fn imd(amps: &[Amp; 4], options: &[Options; 4]) {
    let rows = parallel(amps.len() * 4, |i| {
        let j = i / 4;
        let level = if i % 4 < 2 { -12. } else { 0. };
        let smpte = i % 2 == 0;
        let (f1, f2, mix) = if smpte {
            (60.0, 7000.0, 0.8)
        } else {
            (19000.0, 20000.0, 0.5)
        };
        let (x, n) = signal(RATE, 0.4, |t| {
            amplitude(level) * (mix * (TAU * f1 * t).cos() + (1.0 - mix) * (TAU * f2 * t).cos())
        });
        let mut amp = amps[j].clone();
        let y: Vec<_> = x.iter().map(|&v| amp.step(v)).collect();
        let z = layer_config(options[j], &x);
        let measure = |y: &[f64]| {
            let at = |f| mag(&y[n..], RATE, f);
            let carrier = at(f2);
            if smpte {
                let side = |n: f64| at(f2 - n * f1).hypot(at(f2 + n * f1));
                format!(
                    "{:6.1} / {:6.1} / {:6.1}",
                    db(side(1.) / carrier),
                    db(side(2.) / carrier),
                    db(side(1.).hypot(side(2.)).hypot(side(3.)) / carrier)
                )
            } else {
                format!(
                    "{:6.1} / {:6.1}",
                    db(at(f2 - f1) / carrier),
                    db(at(2.0 * f1 - f2).hypot(at(2.0 * f2 - f1)) / carrier)
                )
            }
        };
        assert_eq!(amp.held, 0);
        format!(
            "IMD fixture {j} {level:+.0} dBFS {}: {} | {}",
            if smpte {
                "SMPTE ±60/±120/total"
            } else {
                "CCIF d2/d3"
            },
            measure(&y),
            measure(&z)
        )
    });
    for row in rows {
        println!("{row}");
    }
}

fn sag() {
    let rows = parallel(18, |i| {
        let feedback = [0.0, 6.0, 14.0][i / 6];
        let level = [0.0, 4.0][(i / 3) % 2];
        let rail = [0.0, -1.0, -2.0][i % 3];
        let opt = Options {
            feedback_db: feedback,
            load: Load::Resistive,
            supply: SupplyKind::Regulated,
            ..Options::silicon()
        };
        let mut amp = Amp::new(opt, Elements::default(), RATE).unwrap();
        amp.set_rail_scale(amplitude(rail));
        let (x, n) = signal(RATE, 0.6, |t| amplitude(level) * (TAU * REF * t).sin());
        let y: Vec<_> = x.into_iter().map(|s| amp.step(s)).collect();
        assert_eq!(amp.held, 0);
        let o = amp.observed();
        let gain = db(mag(&y[n..], RATE, REF)) - level;
        let h3 = db(mag(&y[n..], RATE, 3. * REF) / mag(&y[n..], RATE, REF));
        (feedback, level, rail, gain, h3, o.rail, o.screen[0])
    });
    for group in rows.chunks(3) {
        let nominal = group[0].3;
        for &(feedback, level, rail, gain, h3, b, s) in group {
            println!(
                "static sag: NFB {feedback:.0}, input {level:+.0}, rail {rail:+.0} dB, gain {gain:+.3}, delta {:+.3}, H3 {h3:.1} dBc, B+ {b:.1}, screen {s:.1}",
                gain - nominal
            );
        }
    }
}

fn variants() {
    let base = Options {
        load: Load::Resistive,
        ..Options::silicon()
    };
    let d = Elements::default();
    let cases = [
        (
            "regulated 14dB",
            Options {
                supply: SupplyKind::Regulated,
                ..base
            },
            d,
        ),
        (
            "low feedback 6dB",
            Options {
                load: Load::Resistive,
                ..Options::low_feedback()
            },
            d,
        ),
        ("Schade local loop 0.102", base, Elements::schade()),
        (
            "stiff screen feed 1 kohm",
            base,
            Elements {
                screen_dropper_ohm: 1_000.0,
                ..d
            },
        ),
        (
            "soft screen feed 5.6 kohm",
            base,
            Elements {
                screen_dropper_ohm: 5_600.0,
                ..d
            },
        ),
        (
            "no global feedback",
            Options {
                feedback_db: 0.0,
                ..base
            },
            d,
        ),
        (
            "hot bias 65mA",
            Options {
                idle_ma: 65.0,
                ..base
            },
            d,
        ),
        (
            "cold bias 18mA",
            Options {
                idle_ma: 18.0,
                ..base
            },
            d,
        ),
        (
            "cathodyne",
            Options {
                splitter: Splitter::Cathodyne,
                ..base
            },
            d,
        ),
        (
            "bifilar halves",
            base,
            Elements {
                halves: Halves::Bifilar,
                ..d
            },
        ),
        (
            "ultralinear 43% and cathode bias",
            Options {
                ultralinear: 0.43,
                bias: Bias::Cathode,
                ..base
            },
            d,
        ),
        (
            "tube choke input",
            Options {
                supply: SupplyKind::Rectified {
                    rectifier: Rectifier::Tube,
                    filter: InputFilter::Choke,
                    mains_hz: None,
                },
                ..base
            },
            d,
        ),
        (
            "silicon capacitor input, 50Hz",
            Options {
                supply: SupplyKind::Rectified {
                    rectifier: Rectifier::Silicon,
                    filter: InputFilter::Capacitor,
                    mains_hz: Some(50.0),
                },
                ..base
            },
            d,
        ),
        (
            "hysteresis off",
            Options {
                hysteresis: false,
                ..base
            },
            d,
        ),
    ];
    let rows = parallel(cases.len(), |i| {
        let (name, opt, parts) = cases[i];
        let base = Amp::new(opt, parts, RATE).unwrap();
        let mut out = vec![format!(
            "{name}: source impedance {:.3} ohm, CT common mode {:.2} mH",
            zout(&base),
            parts.common_mode_h() * 1e3
        )];
        let q = base.observed();
        out.push(format!(
            "{name}: idle {:.1}mA Vg {:.1} Vs {:.1}",
            q.plate_a[0] * 1e3,
            q.grid[0],
            q.screen[0]
        ));
        if let SupplyKind::Rectified {
            mains_hz: Some(hz), ..
        } = opt.supply
        {
            let mut amp = base.clone();
            let (x, n) = signal(RATE, 0.6, |_| 0.0);
            let y: Vec<_> = x.into_iter().map(|s| amp.step(s)).collect();
            out.push(format!(
                " idle {:.0} Hz ripple {:.1} dBFS",
                2.0 * hz,
                db(mag(&y[n..], RATE, 2.0 * hz))
            ));
        }
        for (f, level) in [
            (20., 0.),
            (20., -6.),
            (1000., -6.),
            (10000., -6.),
            (1000., 0.),
            (10000., 0.),
            (1000., 12.),
        ] {
            let mut amp = base.clone();
            let (x, n) = signal(RATE, 0.40, |t| amplitude(level) * (TAU * f * t).sin());
            let mut minimum = 1.0f64;
            let mut on = 0.0;
            let y: Vec<_> = x
                .iter()
                .enumerate()
                .map(|(i, &s)| {
                    let y = amp.step(s);
                    if i >= n {
                        let o = amp.observed();
                        minimum = minimum.min(o.plate_a[1]);
                        if o.plate_a[1] < q.plate_a[1] * 0.05 {
                            on += 1.0;
                        }
                    }
                    y
                })
                .collect();
            let rate = 100.0 * on / (y.len() - n) as f64;
            assert_eq!(amp.held, 0, "{name}, {f} Hz {level} dBFS");
            out.push(format!(
                " {f:5.0} {level:+4.0} {}  minimum {:.2}mA cut off {rate:.1}%",
                spectrum(&y[n..], RATE, f, level),
                1e3 * minimum
            ));
        }
        out.join("\n")
    });
    for row in rows {
        println!("{row}");
    }
}

fn robust() {
    let rows = parallel(8, |i| {
        let mut opt = if i % 2 == 0 {
            Options::silicon()
        } else {
            Options::tube_rectifier()
        };
        opt.load = LOADS[(i / 2) % 2];
        if i / 4 == 1 {
            opt.ultralinear = 0.43;
            opt.bias = Bias::Cathode;
        }
        let rate = 192_000.0;
        let mut amp = Amp::new(opt, Elements::default(), rate).unwrap();
        let mut rand = 1u32;
        let mut peak = 0.0f64;
        let mut clamps = 0;
        let n = (rate * 0.06) as usize;
        let mut held_by_case = [0u32; 8];
        for (case, held_here) in held_by_case.iter_mut().enumerate() {
            for s in 0..n {
                rand = rand.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let x = match case {
                    0 => {
                        if s % 2 == 0 {
                            f64::MAX
                        } else {
                            -f64::MAX
                        }
                    }
                    1 => {
                        if s % (n / 5) < n / 10 {
                            100.0
                        } else {
                            -100.0
                        }
                    }
                    2 => rand as f64 / u32::MAX as f64 * 40.0 - 20.0,
                    3 => 100.0,
                    4 => {
                        if s % 2 == 0 {
                            f64::NAN
                        } else {
                            f64::INFINITY
                        }
                    }
                    5 => (TAU * 20.0 * s as f64 / rate).sin() * 10.0,
                    6 => {
                        if s == 0 {
                            1e300
                        } else {
                            0.
                        }
                    }
                    _ => -1e300,
                };
                let held = amp.held;
                let y = amp.step(x);
                if amp.held != held {
                    *held_here += 1;
                }
                assert!(y.is_finite() && y.abs() <= 8.0);
                peak = peak.max(y.abs());
                clamps += usize::from(y.abs() == 8.0);
            }
        }
        let (x, n) = signal(rate, 1.1, |t| 0.01 * (TAU * REF * t).sin());
        let y: Vec<_> = x.iter().map(|&s| amp.step(s)).collect();
        let mut fresh = amp.clone();
        fresh.reset();
        let z: Vec<_> = x.into_iter().map(|s| fresh.step(s)).collect();
        let expected = mag(&z[n..], rate, REF);
        assert!(expected > 0.001, "silent reset reference: {opt:?}");
        let delta = db(mag(&y[n..], rate, REF) / expected);
        assert!(delta.abs() < 0.1, "post-abuse recovery {delta}: {opt:?}");
        let stats = amp.stats();

        format!(
            "robust {opt:?}: peak {peak:.3}, clamps {clamps}, iterations max {}, failed first solves {}, rescued {}, held {} of {} (by case {held_by_case:?}), resets {}, post-abuse gain delta {delta:+.4} dB",
            stats.max_iterations, stats.failures, amp.rescued, amp.held, stats.samples, amp.resets
        )
    });
    for row in rows {
        println!("{row}");
    }
}

/// Overdriven music: the cost section's multitone plus a 13 kHz partial,
/// scaled into the +12 dBFS source ceiling, on the default speaker.
fn stress() {
    let d = Elements::default();
    let mut cases: Vec<(Options, Elements, f64, f64)> =
        [Options::silicon(), Options::tube_rectifier()]
            .into_iter()
            .flat_map(|opt| {
                [(192_000.0, 4.0), (RATE, 4.0), (192_000.0, 2.0)]
                    .map(|(rate, scale)| (opt, d, rate, scale))
            })
            .collect();
    cases.push((Options::silicon(), Elements::schade(), 192_000.0, 4.0));
    cases.push((
        Options {
            splitter: Splitter::Cathodyne,
            ..Options::silicon()
        },
        d,
        192_000.0,
        4.0,
    ));
    let rows = parallel(cases.len(), |i| {
        let (opt, parts, rate, scale) = cases[i];
        let mut amp = Amp::new(opt, parts, rate).unwrap();
        let n = rate as usize;
        let mut peak = 0.0f64;
        let mut jump = 0.0f64;
        let mut last = 0.0;
        for s in 0..n {
            let t = s as f64 / rate;
            let x = scale
                * (0.22 * (TAU * 82.0 * t).sin()
                    + 0.2 * (TAU * 330.0 * t).sin()
                    + 0.13 * (TAU * 1600.0 * t).sin()
                    + 0.06 * (TAU * 6000.0 * t).sin()
                    + 0.04 * (TAU * 13000.0 * t).sin());
            let y = amp.step(x);
            peak = peak.max(y.abs());
            jump = jump.max((y - last).abs());
            last = y;
        }
        let stats = amp.stats();
        format!(
            "stress {:?} {:?} local {} {rate:.0} Hz x{scale}: peak {peak:.3}, largest step {jump:.3}, mean Newton {:.2}, failed first solves {}/s, rescued {}, held {}, resets {}",
            opt.supply,
            opt.splitter,
            parts.local_feedback,
            stats.iterations as f64 / stats.samples as f64,
            stats.failures,
            amp.rescued,
            amp.held,
            amp.resets
        )
    });
    for row in rows {
        println!("{row}");
    }
}

/// The core's share at low frequencies: the circuit with its saturating
/// core and with a linear one (its working-loop inductance, no hysteresis),
/// against the layers with and without the linked core layer.
fn core_share() {
    let points = [
        (20.0, 0.0),
        (30.0, 0.0),
        (40.0, 0.0),
        (60.0, 0.0),
        (20.0, -6.0),
        (40.0, -6.0),
        (1000.0, 0.0),
    ];
    let fixtures: Vec<Options> = [Options::silicon(), Options::tube_rectifier()]
        .into_iter()
        .flat_map(|opt| LOADS.map(|load| Options { load, ..opt }))
        .collect();
    let n = fixtures.len() * points.len();
    let rows = parallel(n, |i| {
        let opt = fixtures[i / points.len()];
        let (f, l) = points[i % points.len()];
        let a = amplitude(l);
        let (x, n0) = signal(RATE, 0.6, |t| a * (TAU * f * t).sin());
        let run_circuit = |linear: bool| {
            let (opt, parts) = if linear {
                (
                    Options {
                        hysteresis: false,
                        ..opt
                    },
                    Elements {
                        saturation_vs: 1e6,
                        ..Elements::default()
                    },
                )
            } else {
                (opt, Elements::default())
            };
            let mut amp = Amp::new(opt, parts, RATE).unwrap();
            let y: Vec<_> = x.iter().map(|&v| amp.step(v)).collect();
            y
        };
        let run_layer = |core: bool| {
            let mut cfg = config(opt);
            if !core {
                for layer in &mut cfg.layers {
                    if let audivane_protocol::HarmonicsLayer::Flux(fl) = layer {
                        fl.enabled = false;
                    }
                }
            }
            let mut stage = Harmonics::try_analysis(&cfg, RATE, 1).unwrap();
            let mut y = x.clone();
            for block in y.chunks_mut(512) {
                stage.process(&mut [block]);
            }
            y
        };
        // Harmonic k against the fundamental's phase, as a fraction of it.
        let rel = |y: &[f64]| -> Vec<(f64, f64)> {
            let y = &y[n0..];
            let (r1, i1) = line(y, RATE, f);
            let (m1, p1) = (r1.hypot(i1), i1.atan2(r1));
            (2..=9)
                .map(|k| {
                    let (r, i) = line(y, RATE, f * k as f64);
                    let (m, p) = (r.hypot(i) / m1, i.atan2(r) - k as f64 * p1);
                    (m * p.cos(), m * p.sin())
                })
                .collect()
        };
        // The core's share (saturating less linear) of H3, H5, H7, and the
        // H3 share's phase against the linear run's H3, degrees.
        let share = |a: &[f64], b: &[f64]| {
            let (a, b) = (rel(a), rel(b));
            let d = |k: usize| (a[k].0 - b[k].0, a[k].1 - b[k].1);
            let (c, t) = (d(1), b[1]);
            let deg = (c.1.atan2(c.0) - t.1.atan2(t.0))
                .to_degrees()
                .rem_euclid(360.0);
            let levels = [1, 3, 5]
                .map(|k| format!("{:6.1}", db(d(k).0.hypot(d(k).1))))
                .join(" ");
            format!("{levels} {deg:4.0}")
        };
        let row = |y: &[f64]| {
            let y = &y[n0..];
            let f1 = mag(y, RATE, f);
            let h: Vec<f64> = (2..=9).map(|k| mag(y, RATE, f * k as f64) / f1).collect();
            let thd = h.iter().map(|v| v * v).sum::<f64>().sqrt();
            format!(
                "{:6.1} {:6.1} {:6.1} {:6.1} {:6.1}",
                db(h[0]),
                db(h[1]),
                db(h[3]),
                db(h[5]),
                db(thd)
            )
        };
        let (cs, cl, ls, ln) = (
            run_circuit(false),
            run_circuit(true),
            run_layer(true),
            run_layer(false),
        );
        format!(
            "{:?} {:?} {f:5.0} {l:+3.0} | {} | {} | {} | {} || core {} | {}",
            opt.load,
            opt.supply,
            row(&cs),
            row(&cl),
            row(&ls),
            row(&ln),
            share(&cs, &cl),
            share(&ls, &ln),
        )
    });
    println!(
        "core: fixture Hz dBFS | CIRCUIT | circuit, LINEAR core | LAYERS | layers, NO core; each H2 H3 H5 H7 THD dBc || the core's share (saturating less linear, complex) H3 H5 H7 and its H3 phase against the rest's, degrees: circuit | layers"
    );
    for r in rows {
        println!("{r}");
    }
}

fn cost() {
    for (rate, load) in [192_000., RATE]
        .into_iter()
        .flat_map(|rate| LOADS.map(|load| (rate, load)))
    {
        let base = Amp::new(
            Options {
                load,
                ..Options::silicon()
            },
            Elements::default(),
            rate,
        )
        .unwrap();
        let x: Vec<_> = (0..(rate * 0.25) as usize)
            .map(|s| {
                let t = s as f64 / rate;
                0.22 * (TAU * 82.0 * t).sin()
                    + 0.2 * (TAU * 330.0 * t).sin()
                    + 0.13 * (TAU * 1600.0 * t).sin()
                    + 0.06 * (TAU * 6000.0 * t).sin()
            })
            .collect();
        let mut us = f64::INFINITY;
        let mut best = dk::Stats::default();
        for _ in 0..3 {
            let mut amp = base.clone();
            let start = Instant::now();
            for &s in &x {
                std::hint::black_box(amp.step(s));
            }
            let t = start.elapsed().as_secs_f64() / x.len() as f64 * 1e6;
            if t < us {
                us = t;
                best = amp.stats();
            }
        }
        let mut l_us = f64::INFINITY;
        for _ in 0..3 {
            let mut stage = Harmonics::try_analysis(
                &config(Options {
                    load,
                    ..Options::silicon()
                }),
                rate,
                1,
            )
            .unwrap();
            let mut data = x.clone();
            let start = Instant::now();
            for block in data.chunks_mut(512) {
                stage.process(&mut [block]);
            }
            std::hint::black_box(data);
            l_us = l_us.min(start.elapsed().as_secs_f64() / x.len() as f64 * 1e6);
        }
        println!(
            "cost {load:?} {rate:.0} Hz: circuit {us:.3} us/sample, layer {l_us:.3} us/sample, {:.1}x, mean/max Newton {:.2}/{}, failures {}, DK partition cycles/step {:?}",
            us / l_us,
            best.iterations as f64 / best.samples as f64,
            best.max_iterations,
            best.failures,
            best.cyc.map(|c| c / best.samples)
        );
    }
}

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let run = |section| args.is_empty() || args.iter().any(|a| a == section);
    for a in &args {
        assert!(
            [
                "response", "sweep", "burst", "imd", "core", "sag", "variants", "robust", "stress",
                "cost"
            ]
            .contains(&a.as_str()),
            "unknown section {a}"
        );
    }
    if ["response", "sweep", "burst", "imd"].into_iter().any(run) {
        let options = [Options::silicon(), Options::tube_rectifier()]
            .into_iter()
            .flat_map(|opt| LOADS.map(|load| Options { load, ..opt }))
            .collect::<Vec<_>>();
        let options: [Options; 4] = options.try_into().unwrap();
        let amps: [Amp; 4] =
            std::array::from_fn(|j| Amp::new(options[j], Elements::default(), RATE).unwrap());
        for (j, amp) in amps.iter().enumerate() {
            println!(
                "fixture {j} {:?} | divider {:.4}, input scale {:.4} | {:?}",
                options[j],
                amp.loop_beta,
                amp.input_scale,
                amp.observed()
            );
        }

        if run("response") {
            response(&amps, &options);
        }
        if run("sweep") {
            sweep(&amps, &options);
        }
        if run("burst") {
            burst(&amps, &options);
        }
        if run("imd") {
            imd(&amps, &options);
        }
    }
    if run("core") {
        core_share();
    }
    if run("sag") {
        sag();
    }
    if run("variants") {
        variants();
    }
    if run("robust") {
        robust();
    }
    if run("stress") {
        stress();
    }
    if run("cost") {
        cost();
    }
}

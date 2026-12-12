//! Offline load-impedance generator: passive electrical models to
//! `crates/protocol/catalog/harmonics_loads.json`.
//!
//! Each archetype is a passive lumped network (DC voice-coil resistance `Re`,
//! voice-coil inductance `j*w*Le + (L2 || R2)`, parallel RLC resonances
//! `R = peak, L = R/(w0 Q), C = 1/(w0^2 L)`, and crossover shunts where needed),
//! evaluated as complex `Z(f)` on 151 log-spaced frequencies from 5 Hz to
//! 100 kHz. Because every element is passive (`R, L, C >= 0`), the phase stays
//! within [-90, +90] degrees everywhere.
//!
//! Regenerate the committed JSON:
//!
//! ```text
//! cargo run --release -p audivane-dsp-core --example harmonics_loadgen \
//!   > crates/protocol/catalog/harmonics_loads.json
//! ```
//!
//! Verify the committed JSON and targets:
//!
//! ```text
//! cargo test -p audivane-dsp-core --example harmonics_loadgen
//! ```

use audivane_protocol::{ImpedanceCurve, ImpedancePoint, LoadKind, LoadPreset};
use std::f64::consts::TAU;
use std::fmt::Write as _;
use std::ops::{Add, Div, Mul};

const POINTS: usize = 151;
const MIN_HZ: f64 = 5.0;
const MAX_HZ: f64 = 100_000.0;

// ------------------------------------------------------------ complex helpers

#[derive(Clone, Copy, Debug)]
struct C {
    re: f64,
    im: f64,
}

impl C {
    const fn new(re: f64, im: f64) -> Self {
        Self { re, im }
    }

    const fn r(re: f64) -> Self {
        Self { re, im: 0.0 }
    }

    fn abs(self) -> f64 {
        self.re.hypot(self.im)
    }

    fn arg_deg(self) -> f64 {
        self.im.atan2(self.re).to_degrees()
    }
}

impl Add for C {
    type Output = Self;
    fn add(self, rhs: Self) -> Self {
        Self::new(self.re + rhs.re, self.im + rhs.im)
    }
}

impl Mul for C {
    type Output = Self;
    fn mul(self, rhs: Self) -> Self {
        Self::new(
            self.re * rhs.re - self.im * rhs.im,
            self.re * rhs.im + self.im * rhs.re,
        )
    }
}

impl Div for C {
    type Output = Self;
    fn div(self, rhs: Self) -> Self {
        let d = rhs.re * rhs.re + rhs.im * rhs.im;
        Self::new(
            (self.re * rhs.re + self.im * rhs.im) / d,
            (self.im * rhs.re - self.re * rhs.im) / d,
        )
    }
}

/// Parallel combination `a || b`.
fn par(a: C, b: C) -> C {
    (a * b) / (a + b)
}

/// Inductor `j * w * L` (`l_h` in henries).
fn ind(w: f64, l_h: f64) -> C {
    C::new(0.0, w * l_h)
}

/// Capacitor `1 / (j * w * C)` (`c_f` in farads).
fn cap(w: f64, c_f: f64) -> C {
    C::new(0.0, -1.0 / (w * c_f))
}

/// Parallel RLC resonance with peak impedance `r_peak` at `f0` and quality
/// factor `q`: `L = R / (w0 Q)`, `C = 1 / (w0^2 L)`.
fn rlc(f: f64, f0: f64, r_peak: f64, q: f64) -> C {
    let x = q * (f / f0 - f0 / f);
    C::r(r_peak) / C::new(1.0, x)
}

/// Lossy voice-coil inductance `j*w*Le + (L2 || R2)` (inductances in mH).
fn voice_coil(w: f64, le_mh: f64, l2_mh: f64, r2: f64) -> C {
    ind(w, le_mh * 1e-3) + par(ind(w, l2_mh * 1e-3), C::r(r2))
}

// --------------------------------------------------------------- load models

struct LoadSpec {
    id: &'static str,
    name: &'static str,
    kind: LoadKind,
    nominal_ohm: f64,
    description: &'static str,
    model: fn(f64) -> C,
}

/// Vented-box woofer motional impedance: the driver's parallel `Res`,
/// `Lces`, `Cmes` (resonance `fs`, mechanical Q `qms`) shunted by the box
/// and port as a series `rb + Lceb + Cmep` branch tuned to `fb` (`Lceb =
/// Lces / alpha`, alpha the compliance ratio). At `fb` the port branch
/// nearly shorts the motional impedance, leaving `Re` plus the box loss.
fn vented(f: f64, res: f64, fs: f64, qms: f64, fb: f64, alpha: f64, rb: f64) -> C {
    let w = TAU * f;
    let w0 = TAU * fs;
    let lces = res / (w0 * qms);
    let cmes = 1.0 / (w0 * w0 * lces);
    let lceb = lces / alpha;
    let cmep = 1.0 / ((TAU * fb).powi(2) * lceb);
    let one = C::r(1.0);
    let port = C::r(rb) + ind(w, lceb) + cap(w, cmep);
    let y = one / C::r(res) + one / ind(w, lces) + one / cap(w, cmes) + one / port;
    one / y
}

fn ported_2way_8(f: f64) -> C {
    let w = TAU * f;
    // Woofer through its low-pass coil (0.35 mH lumped into the series
    // inductance) in parallel with the high-passed tweeter.
    let woofer =
        C::r(5.8) + voice_coil(w, 0.55, 0.34, 17.0) + vented(f, 39.0, 66.0, 4.8, 47.0, 0.89, 1.3);
    let tweeter = C::r(7.4) + cap(w, 4.5e-6) + ind(w, 0.033e-3);
    par(woofer, tweeter)
}

fn sealed_2way_8(f: f64) -> C {
    let w = TAU * f;
    let woofer = C::r(5.6) + voice_coil(w, 0.69, 0.16, 21.0) + rlc(f, 70.0, 19.4, 1.9);
    let tweeter = C::r(6.7) + cap(w, 4.9e-6) + ind(w, 0.031e-3);
    par(woofer, tweeter)
}

fn ported_3way_4(f: f64) -> C {
    let w = TAU * f;
    // Woofer/midrange branch with twin vented-box bass peaks, a 400 Hz
    // crossover hump, and inductive roll-off into the tweeter band.
    let low_mid = C::r(2.35)
        + voice_coil(w, 0.30, 0.30, 4.0)
        + rlc(f, 25.0, 11.0, 3.2)
        + rlc(f, 70.0, 14.0, 3.4)
        + rlc(f, 400.0, 5.5, 1.4);
    // High-pass tweeter branch pulling the treble down to about 3.2 ohm.
    let tweeter = C::r(3.45) + cap(w, 4.7e-6) + ind(w, 0.015e-3);
    par(low_mid, tweeter)
}

fn fullrange_8(f: f64) -> C {
    let w = TAU * f;
    C::r(6.4) + voice_coil(w, 0.19, 0.6, 10.0) + rlc(f, 60.0, 38.6, 5.5)
}

fn electrostatic(f: f64) -> C {
    let w = TAU * f;
    // Series stator/winding resistance plus panel capacitance shunted by
    // step-up transformer magnetising inductance and core loss.
    let panel = par(par(C::r(28.8), cap(w, 6.5e-6)), ind(w, 1.2));
    C::r(1.2) + panel
}

fn headphone_dynamic_300(f: f64) -> C {
    let w = TAU * f;
    C::r(290.0) + ind(w, 1.75e-3) + rlc(f, 90.0, 330.0, 2.2)
}

fn headphone_dynamic_32(f: f64) -> C {
    let w = TAU * f;
    C::r(32.0) + ind(w, 0.03e-3) + rlc(f, 80.0, 13.0, 1.8)
}

fn headphone_planar(_f: f64) -> C {
    C::r(30.0)
}

fn iem_multi_driver(f: f64) -> C {
    let w = TAU * f;
    // Low/mid balanced-armature branch (20 ohm bass, inductive rise) in
    // parallel with a high-pass treble branch (crossover peak near 2 kHz,
    // treble dip near 10 kHz).
    let low_mid = C::r(20.0) + ind(w, 2.2e-3);
    let high = C::r(7.8) + cap(w, 2.5e-6) + ind(w, 0.09e-3);
    par(low_mid, high)
}

const SPECS: &[LoadSpec] = &[
    LoadSpec {
        id: "ported_2way_8",
        name: "Ported two-way bookshelf, 8 Ω",
        kind: LoadKind::Speaker,
        nominal_ohm: 8.0,
        description: "Two-way bass-reflex bookshelf speaker, 8 ohm nominal: vented-box peaks near 32 and 97 Hz with a dip to about 7 ohm at the 47 Hz port tuning, a crossover peak near 2.4 kHz, then the tweeter holds 7 to 10 ohm across 5 to 20 kHz. Model: woofer branch [Re 5.8 ohm + jw*0.55 mH (voice coil and crossover coil) + (0.34 mH || 17 ohm) + vented-box motional impedance (Res 39 ohm, fs 66 Hz, Qms 4.8, compliance ratio 0.89, port tuned to 47 Hz with 1.3 ohm box loss)] in parallel with tweeter branch [7.4 ohm + 4.5 uF + 0.033 mH].",
        model: ported_2way_8,
    },
    LoadSpec {
        id: "sealed_2way_8",
        name: "Sealed two-way, 8 Ω",
        kind: LoadKind::Speaker,
        nominal_ohm: 8.0,
        description: "Two-way closed-box speaker, 8 ohm nominal: one bass peak near 70 Hz, a crossover peak near 2.4 kHz, then the tweeter holds 6.5 to 9.5 ohm across 5 to 20 kHz. Model: woofer branch [Re 5.6 ohm + jw*0.69 mH (voice coil and crossover coil) + (0.16 mH || 21 ohm) + RLC(70 Hz, 19.4 ohm, Q 1.9)] in parallel with tweeter branch [6.7 ohm + 4.9 uF + 0.031 mH].",
        model: sealed_2way_8,
    },
    LoadSpec {
        id: "ported_3way_4",
        name: "Ported three-way floorstander, 4 Ω",
        kind: LoadKind::Speaker,
        nominal_ohm: 4.0,
        description: "Three-way bass-reflex floorstander, 4 ohm nominal, with low minima in the upper bass and treble. Model: woofer/mid branch [Re 2.35 ohm + jw*0.30 mH + (0.30 mH || 4 ohm) + RLC(25 Hz, 11 ohm, Q 3.2) + RLC(70 Hz, 14 ohm, Q 3.4) + RLC(400 Hz, 5.5 ohm, Q 1.4)] in parallel with tweeter branch [3.45 ohm + 4.7 uF + 0.015 mH].",
        model: ported_3way_4,
    },
    LoadSpec {
        id: "fullrange_8",
        name: "High-efficiency full-range driver, 8 Ω",
        kind: LoadKind::Speaker,
        nominal_ohm: 8.0,
        description: "Single high-efficiency full-range cone with no crossover, tall underdamped bass resonance and strong voice-coil rise. Model: Re 6.4 ohm + jw*0.19 mH + (0.6 mH || 10 ohm) + RLC(60 Hz, 38.6 ohm, Q 5.5).",
        model: fullrange_8,
    },
    LoadSpec {
        id: "electrostatic",
        name: "Electrostatic panel",
        kind: LoadKind::Speaker,
        nominal_ohm: 4.0,
        description: "Capacitive electrostatic panel driven through a step-up transformer, high impedance in the bass falling to under 2 ohm at 20 kHz. Model: 1.2 ohm in series with (28.8 ohm || 6.5 uF || 1.2 H).",
        model: electrostatic,
    },
    LoadSpec {
        id: "headphone_dynamic_300",
        name: "Dynamic headphones, 300 Ω",
        kind: LoadKind::Headphone,
        nominal_ohm: 300.0,
        description: "High-impedance open dynamic headphones with a pronounced primary driver resonance and a voice-coil rise to about 365 ohm at 20 kHz. Model: Re 290 ohm + jw*1.75 mH + RLC(90 Hz, 330 ohm, Q 2.2).",
        model: headphone_dynamic_300,
    },
    LoadSpec {
        id: "headphone_dynamic_32",
        name: "Dynamic headphones, 32 Ω",
        kind: LoadKind::Headphone,
        nominal_ohm: 32.0,
        description: "Low-impedance dynamic headphones with a modest bass resonance. Model: Re 32 ohm + jw*0.03 mH + RLC(80 Hz, 13 ohm, Q 1.8).",
        model: headphone_dynamic_32,
    },
    LoadSpec {
        id: "headphone_planar",
        name: "Planar magnetic headphones",
        kind: LoadKind::Headphone,
        nominal_ohm: 30.0,
        description: "Planar magnetic headphones with a flat, purely resistive voice trace. Model: constant Re 30 ohm.",
        model: headphone_planar,
    },
    LoadSpec {
        id: "iem_multi_driver",
        name: "Multi-driver in-ear monitors",
        kind: LoadKind::Headphone,
        nominal_ohm: 20.0,
        description: "Multi-driver balanced-armature in-ear monitors whose crossover swings impedance widely with frequency. Model: low/mid branch (20 ohm + 2.2 mH) in parallel with treble branch (7.8 ohm + 2.5 uF + 0.09 mH).",
        model: iem_multi_driver,
    },
];

fn round_dp(v: f64, decimals: u32) -> f64 {
    let scale = 10f64.powi(decimals as i32);
    let r = (v * scale).round() / scale;
    if r == 0.0 { 0.0 } else { r }
}

fn generate_loads() -> Vec<LoadPreset> {
    let ratio = MAX_HZ / MIN_HZ;
    SPECS
        .iter()
        .map(|spec| {
            let points: Vec<ImpedancePoint> = (0..POINTS)
                .map(|i| {
                    let t = i as f64 / (POINTS - 1) as f64;
                    let hz = if i == 0 {
                        MIN_HZ
                    } else if i == POINTS - 1 {
                        MAX_HZ
                    } else {
                        round_dp(MIN_HZ * ratio.powf(t), 2)
                    };
                    let z = (spec.model)(hz);
                    let ohm = round_dp(z.abs(), 3);
                    let deg = round_dp(z.arg_deg().clamp(-90.0, 90.0), 2);
                    ImpedancePoint {
                        hz,
                        ohm,
                        deg: Some(deg),
                    }
                })
                .collect();
            LoadPreset {
                id: spec.id.to_string(),
                name: spec.name.to_string(),
                kind: spec.kind,
                nominal_ohm: spec.nominal_ohm,
                description: spec.description.to_string(),
                curve: ImpedanceCurve {
                    name: spec.name.to_string(),
                    points,
                },
            }
        })
        .collect()
}

// ---------------------------------------------------------------------- JSON

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < ' ' => write!(out, "\\u{:04x}", c as u32).unwrap(),
            c => out.push(c),
        }
    }
    out
}

fn kind_str(kind: LoadKind) -> &'static str {
    match kind {
        LoadKind::Speaker => "speaker",
        LoadKind::Headphone => "headphone",
    }
}

fn emit_json(loads: &[LoadPreset]) -> String {
    let mut out = String::new();
    writeln!(out, "[").unwrap();
    for (i, load) in loads.iter().enumerate() {
        writeln!(out, "  {{").unwrap();
        writeln!(out, "    \"id\": \"{}\",", json_escape(&load.id)).unwrap();
        writeln!(out, "    \"name\": \"{}\",", json_escape(&load.name)).unwrap();
        writeln!(out, "    \"kind\": \"{}\",", kind_str(load.kind)).unwrap();
        writeln!(out, "    \"nominal_ohm\": {:.1},", load.nominal_ohm).unwrap();
        writeln!(
            out,
            "    \"description\": \"{}\",",
            json_escape(&load.description)
        )
        .unwrap();
        writeln!(out, "    \"curve\": {{").unwrap();
        writeln!(
            out,
            "      \"name\": \"{}\",",
            json_escape(&load.curve.name)
        )
        .unwrap();
        writeln!(out, "      \"points\": [").unwrap();
        for (j, p) in load.curve.points.iter().enumerate() {
            let comma = if j + 1 < load.curve.points.len() {
                ","
            } else {
                ""
            };
            writeln!(
                out,
                "        {{\"hz\": {}, \"ohm\": {}, \"deg\": {}}}{comma}",
                p.hz,
                p.ohm,
                p.deg.unwrap()
            )
            .unwrap();
        }
        writeln!(out, "      ]").unwrap();
        writeln!(out, "    }}").unwrap();
        let comma = if i + 1 < loads.len() { "," } else { "" };
        writeln!(out, "  }}{comma}").unwrap();
    }
    writeln!(out, "]").unwrap();
    out
}

fn main() {
    let loads = generate_loads();
    for load in &loads {
        load.curve
            .validate()
            .unwrap_or_else(|e| panic!("{}: {e}", load.id));
    }
    print!("{}", emit_json(&loads));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find<'a>(loads: &'a [LoadPreset], id: &str) -> &'a LoadPreset {
        loads
            .iter()
            .find(|l| l.id == id)
            .unwrap_or_else(|| panic!("missing load {id}"))
    }

    fn max_in(curve: &ImpedanceCurve, lo: f64, hi: f64) -> (f64, f64) {
        curve
            .points
            .iter()
            .filter(|p| p.hz >= lo && p.hz <= hi)
            .max_by(|a, b| a.ohm.total_cmp(&b.ohm))
            .map(|p| (p.hz, p.ohm))
            .unwrap()
    }

    fn min_in(curve: &ImpedanceCurve, lo: f64, hi: f64) -> (f64, f64) {
        curve
            .points
            .iter()
            .filter(|p| p.hz >= lo && p.hz <= hi)
            .min_by(|a, b| a.ohm.total_cmp(&b.ohm))
            .map(|p| (p.hz, p.ohm))
            .unwrap()
    }

    fn at_hz(curve: &ImpedanceCurve, hz: f64) -> f64 {
        curve
            .points
            .iter()
            .min_by(|a, b| (a.hz - hz).abs().total_cmp(&(b.hz - hz).abs()))
            .unwrap()
            .ohm
    }

    fn within_pct(got: f64, target: f64, pct: f64, label: &str) {
        let rel = (got - target).abs() / target;
        assert!(
            rel <= pct / 100.0,
            "{label}: got {got:.3}, target {target:.3} ({:.1}% off, limit {pct}%)",
            rel * 100.0
        );
    }

    /// A two-way's treble: a crossover peak of 14..20 ohm between 1.5 and
    /// 3.5 kHz, then 6..10 ohm within +-25 degrees across 5..20 kHz.
    fn two_way_treble(c: &ImpedanceCurve, id: &str) {
        let (fx, zx) = max_in(c, 1_000.0, 5_000.0);
        assert!(
            (1_500.0..=3_500.0).contains(&fx),
            "{id} crossover peak hz {fx}"
        );
        assert!((14.0..=20.0).contains(&zx), "{id} crossover peak ohm {zx}");
        for p in c
            .points
            .iter()
            .filter(|p| (5_000.0..=20_000.0).contains(&p.hz))
        {
            assert!(
                (6.0..=10.0).contains(&p.ohm),
                "{id} {} Hz: {} ohm",
                p.hz,
                p.ohm
            );
            let d = p.deg.unwrap();
            assert!(d.abs() <= 25.0, "{id} {} Hz: {d} deg", p.hz);
        }
    }

    #[test]
    fn loads_hit_targets() {
        hit_targets(&generate_loads());
    }

    /// Every load validates and lands on its published shape.
    fn hit_targets(loads: &[LoadPreset]) {
        for l in loads {
            l.curve
                .validate()
                .unwrap_or_else(|e| panic!("{}: {e}", l.id));
            assert_eq!(l.curve.name, l.name, "{}", l.id);
        }

        // ported_2way_8: twin bass peaks near 32 and 97 Hz, port-tuning dip
        // near Re + 1 ohm, min ~6.5, crossover peak 14..20 ohm, then the
        // tweeter holds 6..10 ohm with modest phase across 5..20 kHz.
        let c = &find(loads, "ported_2way_8").curve;
        let (f1, z1) = max_in(c, 20.0, 45.0);
        let (f2, z2) = max_in(c, 65.0, 140.0);
        let (_, zsad) = min_in(c, 38.0, 62.0);
        let (_, zmin) = min_in(c, 150.0, 600.0);
        within_pct(f1, 32.0, 10.0, "ported_2way_8 peak1 hz");
        assert!(z1 > 15.0, "ported_2way_8 peak1 ohm {z1}");
        within_pct(f2, 97.0, 10.0, "ported_2way_8 peak2 hz");
        assert!(z2 > 25.0, "ported_2way_8 peak2 ohm {z2}");
        assert!((6.3..=7.8).contains(&zsad), "ported_2way_8 port dip {zsad}");
        within_pct(zmin, 6.5, 15.0, "ported_2way_8 min ohm");
        two_way_treble(c, "ported_2way_8");

        // sealed_2way_8: one bass peak ~25 ohm near 70 Hz, min ~6 ohm, then
        // the same two-way treble.
        let c = &find(loads, "sealed_2way_8").curve;
        let (fp, zp) = max_in(c, 40.0, 120.0);
        let (_, zmin) = min_in(c, 150.0, 600.0);
        within_pct(fp, 70.0, 15.0, "sealed_2way_8 peak hz");
        within_pct(zp, 25.0, 15.0, "sealed_2way_8 peak ohm");
        within_pct(zmin, 6.0, 15.0, "sealed_2way_8 min ohm");
        two_way_treble(c, "sealed_2way_8");

        // ported_3way_4: peaks near 25 and 70 Hz, min ~3 ohm near 150 Hz, treble dip ~3.2 ohm.
        let c = &find(loads, "ported_3way_4").curve;
        let (f1, z1) = max_in(c, 18.0, 40.0);
        let (f2, z2) = max_in(c, 50.0, 100.0);
        let (fm, zmin) = min_in(c, 100.0, 260.0);
        let (_, ztreb) = min_in(c, 4_000.0, 20_000.0);
        within_pct(f1, 25.0, 15.0, "ported_3way_4 peak1 hz");
        assert!(z1 > 10.0, "ported_3way_4 peak1 ohm {z1}");
        within_pct(f2, 70.0, 15.0, "ported_3way_4 peak2 hz");
        assert!(z2 > 12.0, "ported_3way_4 peak2 ohm {z2}");
        within_pct(fm, 150.0, 25.0, "ported_3way_4 min hz");
        within_pct(zmin, 3.0, 15.0, "ported_3way_4 min ohm");
        within_pct(ztreb, 3.2, 15.0, "ported_3way_4 treble dip ohm");

        // fullrange_8: tall bass peak ~45 ohm near 60 Hz, strong rise to ~30 ohm at 20 kHz.
        let c = &find(loads, "fullrange_8").curve;
        let (fp, zp) = max_in(c, 40.0, 90.0);
        within_pct(fp, 60.0, 15.0, "fullrange_8 peak hz");
        within_pct(zp, 45.0, 15.0, "fullrange_8 peak ohm");
        within_pct(at_hz(c, 20_000.0), 30.0, 15.0, "fullrange_8 20k ohm");

        // electrostatic: ~30 ohm in bass falling capacitively to 1.5..2 ohm at 20 kHz.
        let c = &find(loads, "electrostatic").curve;
        within_pct(at_hz(c, 100.0), 30.0, 15.0, "electrostatic bass ohm");
        let z20k = at_hz(c, 20_000.0);
        assert!(
            (1.4..=2.1).contains(&z20k),
            "electrostatic 20k ohm: {z20k:.3}"
        );
        let p5k = c
            .points
            .iter()
            .min_by(|a, b| (a.hz - 5_000.0).abs().total_cmp(&(b.hz - 5_000.0).abs()))
            .unwrap()
            .deg
            .unwrap();
        assert!(
            p5k < -30.0,
            "electrostatic capacitive phase at 5 kHz: {p5k}"
        );

        // headphone_dynamic_300: ~290 ohm flat with peak ~620 ohm near 90 Hz.
        let c = &find(loads, "headphone_dynamic_300").curve;
        let (fp, zp) = max_in(c, 60.0, 130.0);
        within_pct(fp, 90.0, 15.0, "hd300 peak hz");
        within_pct(zp, 620.0, 15.0, "hd300 peak ohm");
        within_pct(at_hz(c, 1_000.0), 290.0, 15.0, "hd300 1k ohm");
        within_pct(at_hz(c, 10_000.0), 310.0, 5.0, "hd300 10k ohm");
        let z20k = at_hz(c, 20_000.0);
        assert!((350.0..=380.0).contains(&z20k), "hd300 20k ohm {z20k}");

        // headphone_dynamic_32: ~32 ohm with small bass peak ~45 ohm near 80 Hz.
        let c = &find(loads, "headphone_dynamic_32").curve;
        let (fp, zp) = max_in(c, 50.0, 120.0);
        within_pct(fp, 80.0, 15.0, "hd32 peak hz");
        within_pct(zp, 45.0, 15.0, "hd32 peak ohm");
        within_pct(at_hz(c, 1_000.0), 32.0, 15.0, "hd32 1k ohm");

        // headphone_planar: flat ~30 ohm resistive.
        let c = &find(loads, "headphone_planar").curve;
        for p in &c.points {
            within_pct(p.ohm, 30.0, 5.0, "planar ohm");
            assert!(p.deg.unwrap().abs() < 1.0, "planar phase");
        }

        // iem_multi_driver: ~20 ohm bass, rising to ~40 ohm near 2 kHz, falling to ~8 ohm near 10 kHz.
        let c = &find(loads, "iem_multi_driver").curve;
        within_pct(at_hz(c, 50.0), 20.0, 15.0, "iem bass ohm");
        let (fp, zp) = max_in(c, 1_200.0, 3_500.0);
        within_pct(fp, 2_000.0, 15.0, "iem peak hz");
        within_pct(zp, 40.0, 15.0, "iem peak ohm");
        let (fd, zd) = min_in(c, 6_000.0, 16_000.0);
        within_pct(fd, 10_000.0, 20.0, "iem dip hz");
        within_pct(zd, 8.0, 15.0, "iem dip ohm");
    }

    #[test]
    fn shipped_loads_match_generator() {
        // The shipped file carries the generator's loads (by id) and each
        // one validates and meets the same targets; a retune need not be
        // bit-identical to the generator's floats.
        let generated = generate_loads();
        let shipped = audivane_protocol::output_stage::load_presets();
        let ids = |loads: &[LoadPreset]| loads.iter().map(|l| l.id.clone()).collect::<Vec<_>>();
        assert_eq!(
            ids(shipped),
            ids(&generated),
            "crates/protocol/catalog/harmonics_loads.json is out of date; regenerate with: \
             cargo run --release -p audivane-dsp-core --example harmonics_loadgen > crates/protocol/catalog/harmonics_loads.json"
        );
        hit_targets(shipped);
    }
}

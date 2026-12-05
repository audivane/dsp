//! The transformer form of the flux layer through the whole stage: the
//! drive follow's volume moves, an interstage core's own winding, and the
//! single-ended core's polarity against its tube.

#[path = "common/harmonics_wiring.rs"]
mod wiring;

use audivane_dsp_core::harmonics::{Harmonics, HarmonicsAnalysisConfig, VolumePosition};
use audivane_protocol::{DriveFollow, HarmonicsLayer, harmonics_preset};
use std::f64::consts::TAU;

const RATE: f64 = 48_000.0;

fn preset_stage(id: &str) -> HarmonicsAnalysisConfig {
    HarmonicsAnalysisConfig {
        enabled: true,
        layers: vec![harmonics_preset(id).unwrap().to_layer()],
        ..Default::default()
    }
}

fn charged_push_pull_core() -> HarmonicsAnalysisConfig {
    let mut pp = preset_stage("pp_output_transformer");
    pp.volume_position = Some(VolumePosition { first_following: 0 });
    let HarmonicsLayer::Flux(f) = &mut pp.layers[0] else {
        unreachable!("a push-pull transformer");
    };
    f.target_h3_db = -20.0;
    f.calibration_hz = 20.0;
    f.calibration_thd = false;
    pp
}

#[test]
fn a_volume_drop_never_amplifies_the_cores_stored_flux() {
    let mut core = charged_push_pull_core();
    core.dc_block = false;
    let plain = 10f64.powf(
        Harmonics::try_analysis(&core, RATE, 1)
            .unwrap()
            .peak_gain_db()
            / 20.0,
    );
    let (bound, held, dropped) = charged_tails(core);
    assert!(bound <= plain * 1.01);
    let peak = |x: &[f64]| x.iter().fold(0.0_f64, |m, x| m.max(x.abs()));
    let held_peak = peak(&held);
    assert!(
        held_peak > 1e-6,
        "the core must still hold flux at the drop"
    );
    let dropped_peak = peak(&dropped);
    assert!(
        dropped_peak <= 2.0 * held_peak + 1e-5,
        "volume drop lifted {held_peak} to {dropped_peak}"
    );
    assert!(peak(&dropped[4_800..]) < dropped_peak);
}

#[test]
fn a_volume_drop_keeps_a_linked_cores_tail_within_its_certificate() {
    charged_tails(wiring::fitted_system("pp_triode_amp"));
}

fn charged_tails(mut cfg: HarmonicsAnalysisConfig) -> (f64, Vec<f64>, Vec<f64>) {
    cfg.drive_follows_volume = Some(DriveFollow::new(-35.0));
    let mut charged = Harmonics::try_analysis(&cfg, RATE, 1).unwrap();
    let bound = 10f64.powf(charged.peak_gain_db() / 20.0);
    let mut prefix = (0..RATE as usize / 4)
        .map(|i| (TAU * (20.0 * i as f64 / RATE + 0.25)).cos())
        .collect::<Vec<_>>();
    charged.set_master_volume_db(0.0);
    charged.process_layers(&mut [&mut prefix]);
    assert!(prefix.iter().any(|x| x.abs() > 0.1));
    let [held, dropped] = [0.0, -95.0].map(|volume| {
        let mut h = charged.clone();
        h.set_master_volume_db(volume);
        let mut tail = vec![0.0; RATE as usize / 5];
        for block in tail.chunks_mut(256) {
            h.process_layers(&mut [block]);
        }
        assert!(
            tail.iter().all(|x| x.is_finite() && x.abs() <= bound),
            "tail at {volume} dB exceeds {bound}"
        );
        tail
    });
    (bound, held, dropped)
}

/// Loud bass at full volume, then the volume dropped to `drop_db` in
/// silence: the stage's peak over the quiet part, and its certified bound.
#[cfg(feature = "qualification")]
fn tail_after_a_volume_drop(
    mut cfg: HarmonicsAnalysisConfig,
    freq: f64,
    drop_db: f64,
) -> (f64, f64) {
    cfg.drive_follows_volume = Some(DriveFollow::new(-35.0));
    let mut h = Harmonics::try_analysis(&cfg, RATE, 1).unwrap();
    let bound = 10f64.powf(h.peak_gain_db() / 20.0);
    let mut peak = 0.0_f64;
    for phase in [0.0, 0.25, 0.5, 0.75] {
        h.set_master_volume_db(0.0);
        let mut a: Vec<f64> = (0..RATE as usize)
            .map(|i| (TAU * (freq * i as f64 / RATE + phase)).cos())
            .collect();
        h.process_layers(&mut [&mut a]);
        h.set_master_volume_db(drop_db);
        let mut q = vec![0.0; RATE as usize / 2];
        h.process_layers(&mut [&mut q]);
        peak = q.iter().fold(peak, |m, v| m.max(v.abs()));
    }
    (peak, bound)
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_volume_drop_checks_all_core_phases_and_dc_modes() {
    // A core after the volume control: its flux built at full volume must
    // not come out multiplied by the drop's makeup gain, and its bound
    // with the follow on stays that of the core without it.
    let pp = charged_push_pull_core();
    let plain = 10f64.powf(
        Harmonics::try_analysis(&pp, RATE, 1)
            .unwrap()
            .peak_gain_db()
            / 20.0,
    );
    for dc_block in [false, true] {
        let mut cfg = pp.clone();
        cfg.dc_block = dc_block;
        let (peak, bound) = tail_after_a_volume_drop(cfg, 20.0, -95.0);
        println!("pp core, dc {dc_block}: tail {peak:.4}, bound {bound:.4} (no follow {plain:.4})");
        assert!(peak <= bound, "tail {peak} over bound {bound}");
        assert!(
            bound <= plain * 1.01,
            "bound {bound} with follow, {plain} without"
        );
    }
    // A linked system's core.
    let sys = wiring::fitted_system("pp_triode_amp");
    let (peak, bound) = tail_after_a_volume_drop(sys, 20.0, -95.0);
    println!("pp_triode_amp: tail {peak:.4}, bound {bound:.4}");
    assert!(peak <= bound, "tail {peak} over bound {bound}");
}

/// Complex amplitude of harmonic `k` of `freq` over the last second of `y`.
fn bin(y: &[f64], freq: f64, k: usize) -> (f64, f64) {
    let n = RATE as usize;
    let tail = &y[y.len() - n..];
    let (re, im) = tail
        .iter()
        .enumerate()
        .fold((0.0, 0.0), |(re, im), (i, &v)| {
            let w = TAU * freq * k as f64 * i as f64 / RATE;
            (re + v * w.cos(), im - v * w.sin())
        });
    (2.0 * re / n as f64, 2.0 * im / n as f64)
}

#[test]
fn an_interstage_core_has_its_own_winding() {
    // Its primary inductance rolls the bass off -3 dB at its corner, and
    // its secondary passes no DC, with or without an output transformer
    // after it.
    let cfg = preset_stage("interstage_transformer");
    let HarmonicsLayer::Flux(f) = &cfg.layers[0] else {
        unreachable!()
    };
    let corner = f.corner_hz;
    let quiet = 1e-4;
    let run = |cfg: &HarmonicsAnalysisConfig, freq: f64, amp: f64| {
        let mut h = Harmonics::try_analysis(cfg, RATE, 1).unwrap();
        let mut y: Vec<f64> = (0..3 * RATE as usize)
            .map(|i| amp * (TAU * freq * i as f64 / RATE).cos())
            .collect();
        h.process_layers(&mut [&mut y]);
        y
    };
    let y = run(&cfg, corner, quiet);
    let (re, im) = bin(&y, corner, 1);
    let gain = 20.0 * (re.hypot(im) / quiet).log10();
    assert!(
        (gain + 3.01).abs() < 0.1,
        "{gain:.3} dB at its {corner} Hz corner"
    );
    let mut with_output = cfg.clone();
    with_output.output_stage = Some({
        let mut s = audivane_protocol::output_stage::output_stage_preset("set_triode")
            .unwrap()
            .stage
            .clone();
        s.enabled = true;
        s
    });
    for c in [cfg, with_output] {
        for dc_block in [false, true] {
            let mut c = c.clone();
            c.dc_block = dc_block;
            let y = run(&c, 20.0, 1.0);
            let n = RATE as usize;
            let dc = y[y.len() - n..].iter().sum::<f64>() / n as f64;
            assert!(dc.abs() < 1e-6, "DC {dc} on a full-scale 20 Hz tone");
        }
    }
}

/// H2 of the stage's layers for a full-scale `freq` tone, relative to the
/// fundamental's square (its phase against `cos 2ωt` once the fundamental
/// is at zero phase).
fn h2(cfg: &HarmonicsAnalysisConfig, freq: f64) -> (f64, f64) {
    let mut h = Harmonics::try_analysis(cfg, RATE, 1).unwrap();
    let mut y: Vec<f64> = (0..3 * RATE as usize)
        .map(|i| (TAU * freq * i as f64 / RATE).cos())
        .collect();
    h.process_layers(&mut [&mut y]);
    let (a, b) = bin(&y, freq, 1);
    let (c, d) = bin(&y, freq, 2);
    let (m1, p1) = (a.hypot(b), b.atan2(a));
    let (m2, p2) = (c.hypot(d) / m1, d.atan2(c) - 2.0 * p1);
    (m2 * p2.cos(), m2 * p2.sin())
}

#[test]
fn the_single_ended_cores_second_harmonic_opposes_the_tubes() {
    // The plate current sets both the standing flux and the winding drive,
    // so the core's H2 sits against the power triode's: in the runtime
    // circuit study its contribution is 73 to 158 degrees from the tubes'
    // H2 at 20 to 100 Hz (into 8 ohm and the speaker); the other polarity
    // puts it 150 to 170 degrees away from that.
    for id in ["set_amp", "set_amp_cancel", "tape_then_tubes"] {
        let cfg = wiring::fitted_system(id);
        let mut tubes = cfg.clone();
        for l in &mut tubes.layers {
            if let HarmonicsLayer::Flux(f) = l {
                f.enabled = false;
            }
        }
        for freq in [20.0, 28.0, 40.0, 60.0, 100.0] {
            let (wr, wi) = h2(&cfg, freq);
            let (tr, ti) = h2(&tubes, freq);
            let (cr, ci) = (wr - tr, wi - ti);
            let deg = (ci.atan2(cr) - ti.atan2(tr)).to_degrees().rem_euclid(360.0);
            println!("{id} {freq} Hz: core H2 {deg:.0} degrees from the tubes'");
            assert!(
                (45.0..=200.0).contains(&deg),
                "{id} {freq} Hz: {deg:.0} degrees"
            );
        }
    }
}

/// THD (H2 to H5, relative to the fundamental) of the stage's layers for a
/// `freq` tone at `db` dBFS.
fn thd(cfg: &HarmonicsAnalysisConfig, freq: f64, db: f64) -> f64 {
    let amp = 10f64.powf(db / 20.0);
    let mut h = Harmonics::try_analysis(cfg, RATE, 1).unwrap();
    let mut y: Vec<f64> = (0..3 * RATE as usize)
        .map(|i| amp * (TAU * freq * i as f64 / RATE).cos())
        .collect();
    h.process_layers(&mut [&mut y]);
    let (a, b) = bin(&y, freq, 1);
    let f = a.hypot(b);
    (2..=5)
        .map(|k| {
            let (c, d) = bin(&y, freq, k);
            (c * c + d * d) / (f * f)
        })
        .sum::<f64>()
        .sqrt()
}

#[test]
fn the_quieter_alloys_are_cleaner_below_full_output() {
    // The Rayleigh loop is set per material from its data, not from the
    // loop width: below full output the nickel core is cleaner than the
    // grain-oriented steel one (calibrated alike, 1 % THD at rated power in
    // the deep bass), and never dirtier near the floor.
    let at = |id: &str, db: f64| 20.0 * thd(&preset_stage(id), 20.0, db).log10();
    for db in [-40.0, -20.0, -10.0] {
        let (steel, nickel) = (
            at("pp_output_transformer", db),
            at("pp_output_transformer_nickel", db),
        );
        assert!(
            if db < -30.0 {
                nickel <= steel
            } else {
                nickel < steel
            },
            "{db} dBFS: steel {steel:.1}, nickel {nickel:.1} dB THD"
        );
    }
}

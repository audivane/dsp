//! Amp protection at the volume point: the threshold comes from the built
//! circuit, the cap holds the knob there, and the limiter holds the amp's
//! input there.

use audivane_dsp_core::Stage;
use audivane_dsp_core::harmonics::{Harmonics, at_wiring_volume};
use audivane_dsp_core::harmonics_volume::AMP_PROTECTION_MARGIN_DB;
use audivane_protocol::{AmpGain, AmpProtection, HarmonicsConfig, harmonics_system};

const RATE: f64 = 96_000.0;

fn system(id: &str, protection: AmpProtection) -> HarmonicsConfig {
    let mut c = harmonics_system(id).unwrap().to_config();
    c.enabled = true;
    c.amp_protection = protection;
    c
}

/// The output's steady peak for a full-scale 1 kHz sine with the knob at
/// `knob_db`.
fn steady_peak(config: &HarmonicsConfig, knob_db: f64) -> f64 {
    let stage = Harmonics::try_new(&at_wiring_volume(config, knob_db), RATE, 1).unwrap();
    steady_peak_of(stage, knob_db, 0.4)
}

fn steady_peak_of(mut st: Harmonics, knob_db: f64, seconds: f64) -> f64 {
    st.set_master_volume_db(knob_db);
    let w = std::f64::consts::TAU * 1000.0 / RATE;
    let n = (seconds * RATE) as usize;
    let mut y: Vec<f64> = (0..n).map(|i| (w * i as f64).sin()).collect();
    for c in y.chunks_mut(512) {
        st.process(&mut [c]);
    }
    y[n / 2..].iter().fold(0.0, |m, v| m.max(v.abs()))
}

fn db(x: f64) -> f64 {
    20.0 * x.max(1e-12).log10()
}

/// Protection finds the clip from the built circuit, the limiter holds the
/// amp's input there, and below it nothing changes. Without protection
/// the clip point is measured on request, the same. It follows the amp's gain switch: +6 dB of gain moves
/// it 6 dB down the knob.
#[test]
fn protection_finds_the_clip_and_holds_the_amp_below_it() {
    for id in ["set_amp", "pp_triode_amp"] {
        let mut froms = Vec::new();
        for gain in [AmpGain::Unity, AmpGain::Plus6] {
            let with = |p| HarmonicsConfig {
                amp_gain: gain,
                ..system(id, p)
            };
            let (off, lim) = (with(AmpProtection::Off), with(AmpProtection::Limiter));
            let unprotected = Harmonics::try_new(&off, RATE, 1).unwrap();
            assert_eq!(unprotected.amp_protection_db(), None);
            let built = Harmonics::try_new(&lim, RATE, 1).unwrap();
            let from = built
                .amp_protection_db()
                .unwrap_or_else(|| panic!("{id} {gain:?}: protection found no clip"));
            assert!(from < 0.0, "{id}: {from}");
            // The clip point the app shows is the one protection used.
            let clip = built.amp_clip_db().unwrap();
            assert!(
                (clip - from - AMP_PROTECTION_MARGIN_DB).abs() < 1e-9,
                "{id}"
            );
            // Off, the marker's clip point is the same, measured on request.
            assert_eq!(unprotected.amp_clip_db(), None);
            assert_eq!(unprotected.measure_amp_clip_db(), Some(clip), "{id}");
            // Clone the prepared, unplayed paths so each knob setting
            // starts from the same circuit state and measured clip point.
            let window = 0.16;
            let at_from = steady_peak_of(unprotected.clone(), from, window);
            let full_off = steady_peak_of(unprotected.clone(), 0.0, window);
            let full_lim = steady_peak_of(built.clone(), 0.0, window);
            println!(
                "{id} {gain:?}: protection from {from:.1} dB; knob 0 dB: off {:.2} dBFS, limiter {:.2}; off at {from:.1} dB {:.2}",
                db(full_off),
                db(full_lim),
                db(at_from)
            );
            // The limiter holds the amp's input at the threshold's level.
            assert!((db(full_lim) - db(at_from)).abs() < 0.5, "{id}");
            if gain == AmpGain::Plus6 {
                assert!(
                    db(full_off) - db(full_lim) > 0.5,
                    "{id}: amp limiting had no effect"
                );
            }
            // Below the threshold protection changes nothing.
            let below = from - 6.0;
            let below_off = steady_peak_of(unprotected, below, window);
            let below_on = steady_peak_of(built, below, window);
            assert!((db(below_on) - db(below_off)).abs() < 0.01);
            froms.push(from);
        }
        // A stock amp clips at the knob's top; +6 dB of gain, 6 dB lower.
        assert!(froms[0] > -2.0, "{id}: {}", froms[0]);
        assert!((froms[0] - froms[1] - 6.0).abs() < 0.5, "{id}: {froms:?}");
    }
}

/// The gain switch plays louder at the same knob position: +6 dB of gain
/// is 6 dB louder on a clean signal, and the amp clips 6 dB earlier.
#[test]
fn the_gain_switch_plays_louder_at_the_same_knob() {
    let quiet = |gain| {
        let c = HarmonicsConfig {
            amp_gain: gain,
            ..system("set_amp", AmpProtection::Off)
        };
        steady_peak(&c, -30.0)
    };
    let d = db(quiet(AmpGain::Plus6)) - db(quiet(AmpGain::Unity));
    assert!((d - 6.0).abs() < 0.1, "{d}");
    let d = db(quiet(AmpGain::Plus3)) - db(quiet(AmpGain::Unity));
    assert!((d - 3.0).abs() < 0.1, "{d}");
}

/// The gain switch sits after the Source: with the knob at the Source
/// 12 dB down, a source peaking 12 dB over full scale
/// reaches the virtual DAC just under its full scale, and +6 dB of gain
/// never clips it there (it did when the gain rode on the knob).
#[test]
fn the_gain_switch_never_clips_the_virtual_dac() {
    let mut c = system("set_amp", AmpProtection::Off);
    c.amp_gain = AmpGain::Plus6;
    let mut h = Harmonics::try_new(&c, RATE, 1).unwrap();
    assert!(h.knob_at_source());
    h.set_source_clip(true);
    h.set_master_volume_db(-12.0);
    let amp = 10f64.powf(11.9 / 20.0);
    let w = std::f64::consts::TAU * 1000.0 / RATE;
    let mut y: Vec<f64> = (0..(0.2 * RATE) as usize)
        .map(|i| amp * (w * i as f64).sin())
        .collect();
    for c in y.chunks_mut(512) {
        h.process(&mut [c]);
    }
    assert_eq!(h.take_source_clips(), 0);
}

/// Where each system's amp reaches its rails, as a knob level for a
/// full-scale sine at the Source (above 0 dB: it never clips on the knob).
#[test]
#[ignore = "report: cargo test --test amp_protection -- --ignored --nocapture"]
fn systems_clip_points() {
    const HOT_DB: f64 = 20.0;
    for s in audivane_protocol::harmonics_systems() {
        let mut c = s.to_config();
        c.enabled = true;
        c.amp_protection = AmpProtection::Limiter;
        let mut source_v = 0.0;
        for d in &mut c.devices {
            if matches!(d.kind, audivane_protocol::HarmonicsDeviceKind::Source) {
                source_v = d.outputs[0].nominal_peak_v;
                d.outputs[0].nominal_peak_v *= 10f64.powf(HOT_DB / 20.0);
            }
        }
        let clip = Harmonics::try_new(&c, RATE, 1)
            .ok()
            .and_then(|st| st.amp_protection_db());
        match clip {
            Some(from) => println!(
                "{:28} source {source_v:.3} V: clips at knob {:+.1} dB",
                s.id,
                from + audivane_dsp_core::harmonics_volume::AMP_PROTECTION_MARGIN_DB + HOT_DB
            ),
            None => println!(
                "{:28} source {source_v:.3} V: no clip within +{HOT_DB} dB",
                s.id
            ),
        }
    }
}

/// Each system's loudest output (squares and sines at full scale, the
/// knob at its top), at 0 and +6 dB gain and with its Source 12 dB lower.
#[test]
#[ignore = "report: cargo test --test amp_protection -- --ignored --nocapture"]
fn systems_output_peaks() {
    use audivane_protocol::HarmonicsDeviceKind;
    for s in audivane_protocol::harmonics_systems() {
        let mut c = s.to_config();
        c.enabled = true;
        let peak = |c: &HarmonicsConfig| {
            Harmonics::try_new(c, RATE, 1)
                .ok()
                .and_then(|h| h.amp_output_peak_dbfs(f64::INFINITY))
        };
        let unity = peak(&c);
        let mut hot = c.clone();
        hot.amp_gain = AmpGain::Plus6;
        let mut weak = c.clone();
        for d in &mut weak.devices {
            if matches!(d.kind, HarmonicsDeviceKind::Source) {
                d.outputs.iter_mut().for_each(|o| o.nominal_peak_v *= 0.25);
                d.inputs.iter_mut().for_each(|i| i.nominal_peak_v *= 0.25);
            }
        }
        let k1 = if unity.is_some() {
            db(steady_peak(&c, 0.0))
        } else {
            f64::NAN
        };
        println!(
            "{:28} 1 kHz at knob 0: {k1:.2} dBFS; peak {:?} dBFS, +6 dB gain {:?}, Source -12 dB {:?}",
            s.id,
            unity.map(|p| (p * 100.0).round() / 100.0),
            peak(&hot).map(|p| (p * 100.0).round() / 100.0),
            peak(&weak).map(|p| (p * 100.0).round() / 100.0)
        );
    }
}

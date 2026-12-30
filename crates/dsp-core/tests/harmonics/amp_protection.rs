//! Amp protection at the volume point: the threshold comes from the built
//! circuit, the cap holds the knob there, and the limiter holds the amp's
//! input there.

use audivane_dsp_core::Stage;
use audivane_dsp_core::harmonics::Harmonics;
use audivane_dsp_core::harmonics::volume::protect::AMP_PROTECTION_MARGIN_DB;
use audivane_protocol::{AmpGain, AmpProtection, HarmonicsConfig, harmonics_system};

const RATE: f64 = 96_000.0;

fn system(id: &str, protection: AmpProtection) -> HarmonicsConfig {
    let mut c = harmonics_system(id).unwrap().to_config();
    c.enabled = true;
    c.amp_protection = protection;
    c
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

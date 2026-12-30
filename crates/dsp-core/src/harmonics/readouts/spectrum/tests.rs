use super::*;

use audivane_protocol::DitherKind;

const WORD: HarmonicsSpectrumWord = HarmonicsSpectrumWord {
    bits: 24,
    dither: DitherKind::Tpdf,
    source_bits: None,
    source_rate_hz: None,
};

#[test]
fn taper_removes_dc_and_keeps_a_narrow_peak() {
    let rate = 192_000.0;
    let plan = Plan::at(rate, 551.0, -17.0, false);
    let bin_hz = rate / plan.n as f64;
    assert!((bin_hz - 0.732_421_875).abs() < 1e-9);
    let out: Vec<_> = plan.signal(0).iter().map(|&x| x + 0.5).collect();
    let raw = analyse(&out, rate, plan, true);
    // A DC offset would otherwise put its main lobe in bins 1 to 6.
    for &power in &raw.bins[1..BH7.len()] {
        assert!(power < 1e-24, "{power}");
    }
    assert_eq!(raw.bins[plan.bin], 1.0);
    assert!(raw.bins[plan.bin + 1] > 0.1);
    assert!(raw.bins[plan.bin + 6] > 1e-10);
    for offset in [7, 8, 9] {
        assert!(raw.bins[plan.bin - offset] < 1e-28);
        assert!(raw.bins[plan.bin + offset] < 1e-28);
    }
    let line = finish(&raw, HarmonicsSpectrumTrace::Stage, rate, plan, &WORD);
    assert_eq!(line.levels_db.len(), SPECTRUM_POINTS);
    assert_eq!(line.levels_lo_db.len(), SPECTRUM_POINTS);
    assert_eq!(
        line.levels_db
            .iter()
            .copied()
            .fold(f32::NEG_INFINITY, f32::max),
        0.0
    );
    assert!(
        line.levels_db
            .iter()
            .zip(&line.levels_lo_db)
            .all(|(hi, lo)| lo <= hi)
    );
}

#[test]
fn a_coherent_order_stays_on_its_one_point() {
    // 25 Hz at 48 kHz: the points are far denser than the bins, so the
    // fundamental's bin lands on one point and its neighbours show only
    // the noise between bins.
    let cfg = HarmonicsAnalysisConfig::from_preset("se_triode_high_mu").unwrap();
    let s = spectrum(&cfg, 48_000.0, 25.0, -20.0, &[], WORD).unwrap();
    let line = &s.lines[0];
    assert!(!line.windowed);
    let i = s
        .freqs_hz
        .iter()
        .position(|&f| f64::from(f) >= s.freq_hz / (s.freqs_hz[1] / s.freqs_hz[0]).sqrt() as f64)
        .unwrap();
    let peak = (i.saturating_sub(1)..=i + 1)
        .map(|k| line.levels_db[k])
        .fold(f32::NEG_INFINITY, f32::max);
    assert!(peak.abs() < 0.1, "{peak}");
    for k in [i.saturating_sub(4), i + 4] {
        assert!(
            line.levels_db[k] < line.floor_db as f32 + 15.0,
            "{} at {}",
            line.levels_db[k],
            s.freqs_hz[k]
        );
    }
}

#[test]
fn silent_spectrum_is_failed_without_invalid_normalization() {
    let rate = 48_000.;
    let plan = Plan::at(rate, 1000., 0., false);
    let raw = analyse(&vec![0.; 2 * plan.n], rate, plan, false);
    let line = finish(&raw, HarmonicsSpectrumTrace::Stage, rate, plan, &WORD);
    assert!(line.failure.is_some());
    assert!(line.gain_db.is_finite());
    assert!(line.levels_db.iter().all(|x| x.is_finite()));
}

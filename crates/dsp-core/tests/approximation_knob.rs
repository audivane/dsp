//! How well each amp's fitted Approximation follows its Circuit as the
//! master volume (the knob at its Source) drives it: a report.

use audivane_dsp_core::Stage;
use audivane_dsp_core::harmonics::{Harmonics, at_wiring_volume};
use audivane_protocol::{
    HarmonicsConfig, HarmonicsDeviceKind, HarmonicsModelKind, harmonics_system,
};

const RATE: f64 = 96_000.0;

fn with_model(id: &str, model: HarmonicsModelKind) -> HarmonicsConfig {
    let mut c = harmonics_system(id).unwrap().to_config();
    c.enabled = true;
    for d in &mut c.devices {
        if let HarmonicsDeviceKind::Amplifier(amp) = &mut d.kind
            && amp.circuit.is_some()
            && amp.approximation.is_some()
        {
            amp.active_model = model;
        }
    }
    c
}

/// Fundamental (dBFS) and H2, H3, THD (dBc) of a 1 kHz sine at `dbfs`.
fn tone(config: &HarmonicsConfig, knob_db: f64, dbfs: f64) -> [f64; 4] {
    let mut st = Harmonics::try_new(&at_wiring_volume(config, knob_db), RATE, 1).unwrap();
    st.set_master_volume_db(knob_db);
    let w = std::f64::consts::TAU * 1000.0 / RATE;
    let amp = 10f64.powf(dbfs / 20.0);
    let (settle, n) = ((0.25 * RATE) as usize, (0.1 * RATE) as usize);
    let mut y: Vec<f64> = (0..settle + n)
        .map(|i| amp * (w * i as f64).sin())
        .collect();
    for c in y.chunks_mut(512) {
        st.process(&mut [c]);
    }
    let h = |k: f64| {
        let (mut re, mut im) = (0.0, 0.0);
        for (i, v) in y[settle..].iter().enumerate() {
            let ph = k * w * (settle + i) as f64;
            re += v * ph.cos();
            im += v * ph.sin();
        }
        2.0 * f64::hypot(re, im) / n as f64
    };
    let f = h(1.0);
    let hs: Vec<f64> = (2..=9).map(|k| h(k as f64)).collect();
    let db = |x: f64| 20.0 * x.max(1e-15).log10();
    let thd = hs.iter().map(|v| v * v).sum::<f64>().sqrt();
    [db(f), db(hs[0] / f), db(hs[1] / f), db(thd / f)]
}

#[test]
#[ignore = "report: cargo test --test approximation_knob -- --ignored --nocapture"]
fn approximation_across_the_knob() {
    for id in [
        "set_amp",
        "set_amp_cancel",
        "class_ab_ss_amp",
        "class_a_ss_amp",
        "pp_amp",
        "pp_triode_amp",
        "tube_otl_headphone",
        "tube_pre_ss_power",
    ] {
        let circuit = with_model(id, HarmonicsModelKind::Circuit);
        let approx = with_model(id, HarmonicsModelKind::Approximation);
        println!(
            "{id} (1 kHz at -6 dBFS): knob | circuit gain H2 H3 THD | approximation gain H2 H3 THD"
        );
        for knob in [-30.0, -20.0, -12.0, -6.0, 0.0] {
            let c = tone(&circuit, knob, -6.0);
            let a = tone(&approx, knob, -6.0);
            println!(
                "  {knob:+5.0} | {:6.1} {:6.1} {:6.1} {:6.1} | {:6.1} {:6.1} {:6.1} {:6.1} | diff THD {:+5.1}",
                c[0],
                c[1],
                c[2],
                c[3],
                a[0],
                a[1],
                a[2],
                a[3],
                a[3] - c[3]
            );
        }
    }
}

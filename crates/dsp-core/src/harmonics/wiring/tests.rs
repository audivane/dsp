use super::*;

/// A trace after a line stage connected to the next amp reads the jack
/// as playback loads it: the same harmonics as the jack inside the
/// whole path's solve.
#[test]
fn a_trace_after_a_connected_line_stage_reads_the_loaded_jack() {
    use crate::harmonics::{coherent_dft, tone_signal};
    let rate = 96_000.0;
    let mut config = audivane_protocol::harmonics_system("tube_preamps_class_a")
        .unwrap()
        .to_config();
    // No series resistor or input gain between the second line stage
    // and the amp: the two are one solve in playback.
    for edge in &mut config.edges {
        if edge.from.device == "second_preamp" {
            edge.series_ohm = None;
        }
    }
    for device in &mut config.devices {
        if device.id == "power"
            && let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind
        {
            amp.input_gain_db = 0.0;
        }
        if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind
            && let Some(circuit) = &mut amp.circuit
        {
            // At the output rate: one solve per output sample.
            circuit.solver_rate = audivane_protocol::CircuitSolverRate::Output;
        }
    }
    let mut full = Harmonics::try_new(&config, rate, 1).unwrap();
    let mut tap = Harmonics::trace_wiring(&config, rate, "second_preamp", false).unwrap();
    let jack_peak = config
        .devices
        .iter()
        .find(|d| d.id == "second_preamp")
        .unwrap()
        .outputs[0]
        .nominal_peak_v;
    // A loud treble tone, where the amp's input loads the jack (the
    // resistive termination read H2 1.5 dB and H3 4.7 dB off here).
    let (signal, settle, n, w, _) = tone_signal(rate, 10_000.0, 1.0, 0.5, 0.1);
    let mut jack = Vec::with_capacity(signal.len());
    for &x in &signal {
        let mut sample = [x];
        full.process(&mut [&mut sample]);
        let volts = full
            .series
            .iter()
            .find_map(|s| s.circuit.as_ref()?.connected_jack_volts())
            .expect("the line stage and the amp are one solve");
        jack.push(volts / jack_peak);
    }
    let mut traced = signal.clone();
    tap.process(&mut [&mut traced]);
    let level = |y: &[f64]| coherent_dft(&y[settle..], n, w).map(|h| h.norm());
    let (a, b) = (level(&jack), level(&traced));
    assert!(a[1] > 0.05, "{a:?}");
    for k in 1..=3 {
        let diff = crate::math::db::lin_to_db(b[k] / a[k]);
        assert!(diff.abs() < 0.05, "H{k}: {diff} dB ({a:?} {b:?})");
    }
}

#[test]
fn feedback_bass_clipping_keeps_its_fundamental() {
    use audivane_protocol::harmonics_system;
    use std::f64::consts::{PI, TAU};

    let rate = 192_000.0;
    let render = |mut stage: Harmonics, peak: f64, hz: f64| {
        stage.set_master_volume_db(0.0);
        stage.reset();
        let period = (rate / hz) as usize;
        let fade = (rate * 0.035) as usize;
        // Half a second: past the fade-in and the rail settling, then
        // the last four cycles are measured.
        let mut left: Vec<_> = (0..period * hz as usize / 2)
            .map(|i| {
                let t = i.min(fade) as f64 / fade as f64;
                peak * (TAU * i as f64 / period as f64).cos() * (0.5 - 0.5 * (PI * t).cos())
            })
            .collect();
        let mut right = left.clone();
        for (left, right) in left.chunks_mut(128).zip(right.chunks_mut(128)) {
            stage.process(&mut [left, right]);
        }
        assert!(left.iter().chain(&right).all(|sample| sample.is_finite()));
        let steady = &left[left.len() - period * 4..];
        let (fundamental, peak, min_cycle_peak) = steady.chunks_exact(period).fold(
            (f64::INFINITY, 0.0_f64, f64::INFINITY),
            |(fundamental, peak, min_peak), cycle| {
                let (re, im, cycle_peak) = cycle.iter().enumerate().fold(
                    (0.0, 0.0, 0.0_f64),
                    |(re, im, p), (i, &sample)| {
                        let (sin, cos) = (TAU * i as f64 / period as f64).sin_cos();
                        (re + sample * cos, im + sample * sin, p.max(sample.abs()))
                    },
                );
                (
                    fundamental.min(2.0 * re.hypot(im) / period as f64),
                    peak.max(cycle_peak),
                    min_peak.min(cycle_peak),
                )
            },
        );
        let min_quarter_rms = steady
            .chunks_exact(period / 4)
            .map(|quarter| {
                (quarter.iter().map(|x| x * x).sum::<f64>() / quarter.len() as f64).sqrt()
            })
            .fold(f64::INFINITY, f64::min);
        let stats = stage.last_circuit().unwrap().solve_stats();
        (fundamental, peak, min_cycle_peak, min_quarter_rms, stats)
    };

    let mut failures = Vec::new();
    // One representative wired feedback amp.
    for id in ["class_ab_ss_amp"] {
        let graph = harmonics_system(id).unwrap().to_config();
        let stage = Harmonics::try_new(&graph, rate, 2).unwrap();
        let wiring = FitWiring::new(&graph, "power").unwrap();
        let isolated = wiring.reference(None, rate).unwrap();
        let input = wiring.device.inputs[0].nominal_peak_v;
        let output = wiring.device.outputs[0].nominal_peak_v;
        for hz in [160.0, 40.0] {
            for db in [6.0, 12.0] {
                for (path, stage, peak, scale) in [
                    ("playback", &stage, db_to_lin(db), 1.0),
                    ("isolated", &isolated, input * db_to_lin(db), output),
                ] {
                    let (f1, peak, min_peak, quarter, stats) = render(stage.clone(), peak, hz);
                    eprintln!(
                        "{id} {path} {hz} Hz +{db} dBFS: f1={:.6} peak={:.6} min_peak={:.6} quietest_quarter={:.6} {stats:?}",
                        f1 / scale,
                        peak / scale,
                        min_peak / scale,
                        quarter / scale
                    );
                    if !(f1 > 0.08 * scale
                        && peak < 2.0 * scale
                        && min_peak > 0.12 * scale
                        && quarter > 0.025 * scale)
                    {
                        failures.push(format!("{id} {path} {hz} Hz +{db} dBFS"));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

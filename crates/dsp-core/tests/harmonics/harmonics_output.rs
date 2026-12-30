//! The harmonics output stage inside the stage and the chain: the live tap
//! reads the loaded graph output, the readouts include it in closed form as a
//! simulation of the whole stage measures it, and the peak bound holds.

use audivane_dsp_core::Stage;
use audivane_dsp_core::harmonics::{Harmonics, HarmonicsAnalysisConfig};
use audivane_protocol::output_stage::{ImpedanceCurve, ImpedancePoint, LoadRef};
use audivane_protocol::{OutputResonance, OutputStage};
use std::f64::consts::TAU;

type C = audivane_dsp_core::Complex64;

/// A parallel RLC peak: `R = peak`, `L = R / (ω0 Q)`, `C = 1 / (ω0² L)`.
fn par_rlc(s: C, f0: f64, peak: f64, q: f64) -> C {
    let w0 = TAU * f0;
    let l = peak / (w0 * q);
    let c = 1.0 / (w0 * w0 * l);
    1.0 / (1.0 / peak + 1.0 / (s * l) + s * c)
}

/// The ported 2-way of the reference numbers, as a curve with phase.
fn ported() -> LoadRef {
    let points = (0..240)
        .map(|i| {
            let hz = 10.0 * 10f64.powf(4.0 * f64::from(i) / 239.0);
            let s = C::new(0.0, TAU * hz);
            let z = 5.8
                + s * 0.15e-3
                + 1.0 / (1.0 / (s * 0.6e-3) + 1.0 / 6.0)
                + par_rlc(s, 32.0, 14.0, 3.0)
                + par_rlc(s, 95.0, 26.0, 2.5)
                + par_rlc(s, 2_200.0, 6.0, 1.2);
            ImpedancePoint {
                hz,
                ohm: z.norm(),
                deg: Some(z.arg().to_degrees()),
            }
        })
        .collect();
    LoadRef::Curve(ImpedanceCurve {
        name: "ported".into(),
        points,
    })
}

fn output_stage() -> OutputStage {
    OutputStage {
        feedback: None,
        enabled: true,
        preset: None,
        source_ohm: 3.0,
        nominal_ohm: 8.0,
        low_hz: Some(15.0),
        high: Some(OutputResonance {
            hz: 40_000.0,
            q: 0.7,
        }),
        load: Some(ported()),
    }
}

fn layers(ids: &[&str]) -> HarmonicsAnalysisConfig {
    HarmonicsAnalysisConfig {
        enabled: true,
        layers: ids
            .iter()
            .map(|id| HarmonicsAnalysisConfig::from_preset(id).unwrap().layers[0].clone())
            .collect(),
        ..Default::default()
    }
}

fn with_output(mut c: HarmonicsAnalysisConfig) -> HarmonicsAnalysisConfig {
    c.output_stage = Some(output_stage());
    c
}

#[test]
fn full_scale_stays_within_the_bound_with_an_output_stage() {
    let rate = 96_000.0;
    {
        let cfg = with_output(layers(&["triode", "output_transformer"]));
        let stage = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
        let bound = 10f64.powf(stage.peak_gain_db() / 20.0);
        // The output stage adds its L1 norm to layers that do not depend on
        // it (a transformer core does: on the bench it runs through the DC
        // blocker, in front of a transformer stage it does not).
        let tube = with_output(layers(&["triode", "tape"]));
        let with = Harmonics::try_analysis(&tube, rate, 1).unwrap();
        let plain = {
            let mut c = tube.clone();
            c.output_stage = None;
            Harmonics::try_analysis(&c, rate, 1).unwrap()
        };
        assert!(
            (with.peak_gain_db() - plain.peak_gain_db() - 20.0 * with.output_l1().log10()).abs()
                < 1e-9
        );
        // Full-scale squares and sines, the impulse response's sign
        // pattern, and noise.
        let n = 1 << 18;
        let mut h = vec![0.0; n];
        h[0] = 1.0;
        {
            let mut alone = Harmonics::try_analysis(
                &with_output(HarmonicsAnalysisConfig {
                    enabled: true,
                    layers: Vec::new(),
                    ..Default::default()
                }),
                rate,
                1,
            )
            .unwrap();
            alone.process(&mut [h.as_mut_slice()]);
        }
        let mut seed = 1u64;
        let mut inputs: Vec<Vec<f64>> = vec![(0..n).map(|i| h[n - 1 - i].signum()).collect()];
        for f in [30.0, 95.0, 1_000.0, 9_000.0, 19_000.0] {
            inputs.push(
                (0..n)
                    .map(|i| (TAU * f * i as f64 / rate).sin().signum())
                    .collect(),
            );
            inputs.push((0..n).map(|i| (TAU * f * i as f64 / rate).sin()).collect());
        }
        inputs.push(
            (0..n)
                .map(|_| {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                    ((seed >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0
                })
                .collect(),
        );
        for mut x in inputs {
            let mut st = stage.clone();
            st.reset();
            st.process(&mut [x.as_mut_slice()]);
            let peak = x.iter().fold(0.0f64, |m, v| m.max(v.abs()));
            assert!(peak <= bound, "{peak} > {bound}");
        }
    }
}

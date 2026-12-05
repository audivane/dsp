//! Each circuit preset at rest (silent input) on the default speaker: its
//! output's level and largest component, at 44.1 kHz.
//!
//! ```text
//! cargo run --release -p audivane-dsp-core --example probe_circuit_hum
//! ```

use audivane_dsp_core::Stage;
use audivane_dsp_core::harmonics::Harmonics;
use audivane_protocol::circuit::circuit_presets;
use audivane_protocol::{
    HARMONICS_LINE_PEAK_V, HarmonicsConfig, HarmonicsDevice, HarmonicsInputJack,
    HarmonicsJackLevel, LoadRef,
};

fn main() {
    let rate = 44_100.0;
    for p in circuit_presets() {
        let mut load = HarmonicsInputJack::line();
        load.level = p.circuit.output_level();
        if load.level == HarmonicsJackLevel::Speaker {
            load.impedance = LoadRef::Archetype {
                id: audivane_protocol::output_stage::DEFAULT_LOAD.into(),
            };
            load.nominal_peak_v = 12.0;
        }
        let amp = HarmonicsDevice::with_circuit("amp", p.circuit.clone(), load.nominal_peak_v);
        let cfg = HarmonicsConfig::linear(vec![amp], load, HARMONICS_LINE_PEAK_V);
        let mut st = Harmonics::try_new(&cfg, rate, 1).expect("stage");
        let mut y = vec![0.0; rate as usize * 2];
        for c in y.chunks_mut(512) {
            st.process(&mut [c]);
        }
        let tail = &y[rate as usize..];
        let rms = (tail.iter().map(|v| v * v).sum::<f64>() / tail.len() as f64).sqrt();
        let peak = tail.iter().fold(0.0f64, |a, v| a.max(v.abs()));
        let mut best = (0.0, 0.0);
        for f in (10..2000).step_by(10) {
            let w = std::f64::consts::TAU * f as f64 / rate;
            let (mut s, mut c) = (0.0, 0.0);
            for (i, v) in tail.iter().enumerate() {
                s += v * (w * i as f64).sin();
                c += v * (w * i as f64).cos();
            }
            let a = 2.0 * (s * s + c * c).sqrt() / tail.len() as f64;
            if a > best.1 {
                best = (f as f64, a);
            }
        }
        println!(
            "{:>24}: rms {:.1} dBFS, peak {:.1} dBFS, largest {:.0} Hz at {:.1} dBFS",
            p.id,
            20.0 * rms.log10(),
            20.0 * peak.log10(),
            best.0,
            20.0 * best.1.log10()
        );
    }
}

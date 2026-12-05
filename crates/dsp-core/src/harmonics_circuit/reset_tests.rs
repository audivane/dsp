//! `reset` returns a circuit stage to its freshly built state.

use crate::{Stage, harmonics::Harmonics};
use audivane_protocol::{
    CircuitSolverRate, HarmonicsDeviceKind, HarmonicsModelKind, harmonics_systems,
};
use std::f64::consts::TAU;

const RATE: usize = 48_000;
const BLOCK: usize = 128;

/// `frames` of stereo input from `f`, rendered in callbacks.
fn render(stage: &mut Harmonics, frames: usize, f: impl Fn(usize) -> [f64; 2]) -> Vec<f64> {
    let mut out = Vec::with_capacity(2 * frames);
    for start in (0..frames).step_by(BLOCK) {
        let n = BLOCK.min(frames - start);
        let mut left: Vec<f64> = (start..start + n).map(|i| f(i)[0]).collect();
        let mut right: Vec<f64> = (start..start + n).map(|i| f(i)[1]).collect();
        stage.process(&mut [&mut left, &mut right]);
        out.extend(left.into_iter().zip(right).flat_map(|(l, r)| [l, r]));
    }
    out
}

/// An impulse, then a tone under the clip.
fn probe(i: usize) -> [f64; 2] {
    if i == 0 {
        return [0.5, -0.25];
    }
    let phase = TAU * (i * 1_000 % RATE) as f64 / RATE as f64;
    [0.3 * phase.sin(), 0.2 * phase.cos()]
}

// Disjoint catalog slices keep every stored-state implementation in
// default, without running every circuit in one scheduling unit.
#[test]
fn reset_matches_fresh_circuits_0() {
    let count = harmonics_systems()
        .iter()
        .filter(|s| {
            s.config.devices.iter().any(|d| {
                matches!(&d.kind,
            HarmonicsDeviceKind::Amplifier(amp) if amp.circuit.is_some())
            })
        })
        .count();
    assert!(count >= 8, "{count} circuit systems");
    assert_reset_matches_fresh(0);
}

#[test]
fn reset_matches_fresh_circuits_1() {
    assert_reset_matches_fresh(1);
}

#[test]
fn reset_matches_fresh_circuits_2() {
    assert_reset_matches_fresh(2);
}

#[test]
fn reset_matches_fresh_circuits_3() {
    assert_reset_matches_fresh(3);
}

/// A hot history at Standard, reset, then compare to a fresh render.
/// The tube/preamp hybrid can differ by one rounding (4e-16).
fn assert_reset_matches_fresh(shard: usize) {
    let mut tested = 0;
    let mut differ = Vec::new();
    for system in harmonics_systems().iter().skip(shard).step_by(4) {
        let mut config = system.to_config();
        let mut circuit = false;
        for device in &mut config.devices {
            if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind
                && let Some(model) = &mut amp.circuit
            {
                amp.active_model = HarmonicsModelKind::Circuit;
                model.solver_rate = CircuitSolverRate::Standard;
                circuit = true;
            }
        }
        if !circuit {
            continue;
        }
        let fresh = Harmonics::try_new(&config, RATE as f64, 2).unwrap();
        let mut reference = fresh.clone();
        let expected = render(&mut reference, 4 * BLOCK, probe);
        let mut used = fresh.clone();
        render(&mut used, 16 * BLOCK, |i| {
            let phase = TAU * (i * 440 % RATE) as f64 / RATE as f64;
            [2.0 * phase.sin(), 2.0 * phase.cos()]
        });
        used.reset();
        let after = render(&mut used, 4 * BLOCK, probe);
        let worst = expected
            .iter()
            .zip(&after)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0, f64::max);
        if worst > 1e-12 {
            differ.push(format!("{} by {worst:e}", system.id));
        }
        tested += 1;
    }
    assert!(tested > 0, "shard {shard} contained no circuits");
    assert!(differ.is_empty(), "differ after reset: {differ:?}");
}

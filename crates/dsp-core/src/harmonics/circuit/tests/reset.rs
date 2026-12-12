//! Circuit reset, full restore and signal recovery.

use super::super::{Amp, load::LoadState, mosfet};
use crate::{
    Stage,
    harmonics::{Harmonics, output_stage::Load},
};
use audivane_protocol::circuit::{
    MOSFET_FOLLOWER_REFERENCE, PP_TRIODE_REFERENCE, SE_TRIODE_REFERENCE, SupplyKind,
};
use audivane_protocol::{
    CircuitModel, CircuitSolverRate, HarmonicsDeviceKind, HarmonicsModelKind, LoadRef,
    harmonics_systems,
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

// Each circuit model once in routine runs, with the SET's tube rectifier
// and cathode bias supplies (their own stored state). The whole catalog
// runs under `qualification`.
#[test]
fn reset_matches_fresh_tube_circuits() {
    assert_reset_matches_fresh(|id| {
        matches!(
            id,
            "set_amp_rectified" | "set_amp_cathode_bias" | "pp_amp" | "pp_triode_amp"
        )
    });
}

#[test]
fn reset_matches_fresh_line_and_solid_state_circuits() {
    assert_reset_matches_fresh(|id| {
        matches!(
            id,
            "class_ab_ss_amp" | "class_a_ss_amp" | "tube_output_stage"
        )
    });
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_reset_matches_fresh_circuits() {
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
    assert_reset_matches_fresh(|_| true);
}

/// A hot history at Standard, reset, then compare to a fresh render.
/// The tube/preamp hybrid can differ by one rounding (4e-16).
fn assert_reset_matches_fresh(selected: impl Fn(&str) -> bool) {
    let mut tested = 0;
    let mut differ = Vec::new();
    for system in harmonics_systems().iter().filter(|s| selected(&s.id)) {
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
    assert!(tested > 0, "no circuits selected");
    assert!(differ.is_empty(), "differ after reset: {differ:?}");
}

fn restore_load() -> Load {
    Load::from_ref(&LoadRef::Archetype {
        id: "ported_2way_8".into(),
    })
    .unwrap()
}

/// Full restore replays the checkpoint bit for bit. Signal recovery restores
/// its speaker-load history and held output while keeping the newer supply state.
fn assert_restore_contract<S: std::fmt::Debug + PartialEq>(
    mut amp: Amp,
    recovery_state: impl Fn(&Amp) -> (&LoadState, S),
) {
    let play = |amp: &mut Amp, frames: usize, gain: f64| {
        let cap = amp.iter_cap();
        (0..frames)
            .map(|i| {
                let (output, work) = amp.tick(gain * probe(i)[0], 1, cap, cap * 3);
                (output.expect("restore probe converges").to_bits(), work)
            })
            .collect::<Vec<_>>()
    };

    play(&mut amp, BLOCK, 0.5);
    let checkpoint = amp.snapshot();
    let held = amp.held().to_bits();
    let (load, supply) = recovery_state(&amp);
    let load = load.clone();

    amp.restore(&checkpoint);
    let expected = play(&mut amp, BLOCK, 1.0);
    play(&mut amp, 3 * BLOCK, 1.5);
    let (advanced_load, advanced_supply) = recovery_state(&amp);
    assert_ne!(advanced_load, &load, "the speaker-load history changed");
    assert_ne!(advanced_supply, supply, "the supply advanced");
    assert_ne!(amp.held().to_bits(), held, "the signal state changed");

    amp.recover_signal(&checkpoint);
    assert_eq!(amp.held().to_bits(), held);
    let (recovered_load, recovered_supply) = recovery_state(&amp);
    assert_eq!(recovered_load, &load, "recover the speaker-load history");
    assert_eq!(
        recovered_supply, advanced_supply,
        "preserve the supply state"
    );

    amp.restore(&checkpoint);
    let (restored_load, restored_supply) = recovery_state(&amp);
    assert_eq!(restored_load, &load);
    assert_eq!(restored_supply, supply);
    assert_eq!(amp.held().to_bits(), held);
    assert_eq!(play(&mut amp, BLOCK, 1.0), expected);
}

#[test]
fn set_restore_and_recovery_keep_their_respective_supply_histories() {
    let mut parts = SE_TRIODE_REFERENCE;
    parts.supply.kind = SupplyKind::TubeRectifier;
    parts.supply.mains_hz = Some(50.0);
    let amp = Amp::build(&CircuitModel::SeTriode(parts), &restore_load(), RATE as f64).unwrap();
    assert_restore_contract(amp, |amp| {
        let Amp::SeTriode(amp) = amp else {
            unreachable!()
        };
        amp.recovery_test_state()
    });
}

#[test]
fn pp_triode_restore_and_recovery_keep_their_respective_supply_histories() {
    let mut parts = PP_TRIODE_REFERENCE;
    parts.supply.mains_hz = Some(50.0);
    let amp = Amp::build(&CircuitModel::PpTriode(parts), &restore_load(), RATE as f64).unwrap();
    assert_restore_contract(amp, |amp| {
        let Amp::PpTriode(amp) = amp else {
            unreachable!()
        };
        amp.recovery_test_state()
    });
}

#[test]
fn mosfet_restore_and_recovery_keep_their_respective_supply_histories() {
    let mut parts = MOSFET_FOLLOWER_REFERENCE;
    parts.supply.regulated = false;
    parts.supply.mains_hz = Some(50.0);
    // The two-lane chassis has separately advanced supply filters.
    let amp = mosfet::Amp::new_for_chassis(&parts, &restore_load(), RATE as f64, 2).unwrap();
    assert_restore_contract(Amp::Mosfet(Box::new(amp)), |amp| {
        let Amp::Mosfet(amp) = amp else {
            unreachable!()
        };
        amp.recovery_test_state()
    });
}
